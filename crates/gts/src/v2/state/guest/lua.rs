// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc.
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Integer-only Lua 5.4 chunks and entry functions. Only locals, the opaque argument,
//! byte, char and admitted gts functions are visible. Compile the complete
//! source before evaluating the chunk. There is no ambient library lookup.

use super::{Cost, Error, Handle, Plain, Runtime};

/// Lua 5.4 integer subset and target-specific memory accounting.
pub const RUNTIME: Runtime<'static> = Runtime {
    build: if usize::BITS == 64 {
        "purrdf-lua-5.4.0-64"
    } else {
        "purrdf-lua-5.4.0-32"
    },
    features: "integer-chunk-1",
    meter: 2,
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Token<'a> {
    Name(&'a str),
    Number(i64),
    Symbol(&'a str),
    End,
}

struct Scanner<'a> {
    source: &'a str,
    token: Token<'a>,
}

impl<'a> Scanner<'a> {
    fn bump(&mut self) -> Result<Token<'a>, Error> {
        let previous = self.token;
        let input = loop {
            let input = self
                .source
                .trim_start_matches([' ', '\t', '\r', '\n', '\x0c', '\x0b']);
            if let Some(rest) = input.strip_prefix("--") {
                if rest
                    .strip_prefix('[')
                    .is_some_and(|tail| tail.trim_start_matches('=').starts_with('['))
                {
                    return Err(Error::Unsupported);
                }
                self.source = rest.find(['\n', '\r']).map_or("", |end| &rest[end..]);
            } else {
                break input;
            }
        };
        let Some(&first) = input.as_bytes().first() else {
            self.token = Token::End;
            return Ok(previous);
        };
        let bytes = input.as_bytes();
        let mut length = 1;
        self.token = if first.is_ascii_alphabetic() || first == b'_' {
            while bytes
                .get(length)
                .is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'_')
            {
                length += 1;
            }
            Token::Name(&input[..length])
        } else if first.is_ascii_digit() {
            while bytes.get(length).is_some_and(u8::is_ascii_digit) {
                length += 1;
            }
            if bytes
                .get(length)
                .is_some_and(|b| b.is_ascii_alphabetic() || *b == b'.')
            {
                return Err(Error::Unsupported);
            }
            Token::Number(input[..length].parse().map_err(Error::GuestLuaInteger)?)
        } else {
            if matches!(
                bytes.get(..2),
                Some(b"//" | b"<<" | b">>" | b"<=" | b">=" | b"==" | b"~=")
            ) {
                length = 2;
            } else if b"/^:#[]'\"".contains(&first) {
                return Err(Error::Unsupported);
            } else if !b"{}()<>+-*,.%=&|~;".contains(&first) {
                return Err(Error::Invalid);
            }
            Token::Symbol(&input[..length])
        };
        self.source = &input[length..];
        Ok(previous)
    }

    fn require(&mut self, token: Token<'_>) -> Result<(), Error> {
        if self.bump()? == token {
            Ok(())
        } else {
            Err(Error::Invalid)
        }
    }

    fn identifier(&mut self) -> Result<&'a str, Error> {
        let Token::Name(name) = self.bump()? else {
            return Err(Error::Invalid);
        };
        if name == "_ENV" {
            return Err(Error::Unsupported);
        }
        if matches!(
            name,
            "and"
                | "break"
                | "do"
                | "else"
                | "elseif"
                | "end"
                | "false"
                | "for"
                | "function"
                | "goto"
                | "if"
                | "in"
                | "local"
                | "nil"
                | "not"
                | "or"
                | "repeat"
                | "return"
                | "then"
                | "true"
                | "until"
                | "while"
        ) {
            return Err(Error::Invalid);
        }
        Ok(name)
    }
}

#[derive(Clone, Copy)]
enum Instruction<'a> {
    Literal(i64),
    Logical(bool),
    Enter(&'a str, usize),
    Assign(usize),
    Branch(usize),
    Jump(usize),
    Local(usize),
    Invoke(&'a str, usize),
    Calculate(&'a str),
    Drop,
    Return,
}

#[derive(Clone, Copy)]
enum Pending<'a> {
    Group(Option<&'a str>, usize),
    Operator(&'a str),
}

fn precedence(op: &str) -> u8 {
    match op {
        "==" | "~=" | "<" | ">" | "<=" | ">=" => 1,
        "|" => 2,
        "~" => 3,
        "&" => 4,
        "<<" | ">>" => 5,
        "+" | "-" => 6,
        "*" | "//" | "%" => 7,
        "neg" | "inv" => 8,
        _ => 0,
    }
}

struct Scope {
    locals: usize,
    guard: usize,
    repeat: Option<usize>,
    alternative: bool,
}

struct Compiler<'a> {
    scopes: Vec<Scope>,
    width: usize,
    scan: Scanner<'a>,
    locals: Vec<&'a str>,
    pending: Vec<Pending<'a>>,
    instructions: Vec<Instruction<'a>>,
}

impl<'a> Compiler<'a> {
    fn function(&mut self, handle: &mut Handle<'_, '_>, root: &'a str) -> Result<(), Error> {
        let name = if root == "gts" {
            self.scan.require(Token::Symbol("."))?;
            let name = self.scan.identifier()?;
            if !matches!(
                name,
                "input" | "read" | "observe" | "write" | "output" | "effect"
            ) {
                return Err(Error::Unsupported);
            }
            handle.authorize_import(name)?;
            name
        } else if matches!(root, "byte" | "char") {
            root
        } else {
            return Err(Error::Unsupported);
        };
        self.scan.require(Token::Symbol("("))?;
        self.pending.push(Pending::Group(Some(name), 0));
        Ok(())
    }

    fn lookup(&self, name: &str, handle: &mut Handle<'_, '_>) -> Result<Option<usize>, Error> {
        let comparisons = (self.locals.len() as u64)
            .checked_mul(name.len() as u64 + 1)
            .ok_or(Error::Overflow)?;
        handle.fuel.charge(Cost::Compilation, comparisons)?;
        Ok(self.locals.iter().rposition(|&local| local == name))
    }

    fn expression(&mut self, handle: &mut Handle<'_, '_>) -> Result<(), Error> {
        let mut operand = true;
        let mut groups = 0_usize;
        loop {
            handle.fuel.charge(Cost::Compilation, 1)?;
            let depth = self.pending.len() + self.scopes.len();
            if depth > 1024 {
                return Err(Error::Capacity {
                    resource: super::Resource::Work,
                    requested: depth as u64,
                });
            }
            if operand {
                match self.scan.bump()? {
                    Token::Number(n) => self.instructions.push(Instruction::Literal(n)),
                    Token::Name(name @ ("true" | "false")) => {
                        self.instructions.push(Instruction::Logical(name == "true"));
                    }
                    Token::Name(name) => {
                        if let Some(i) = self.lookup(name, handle)? {
                            self.instructions.push(Instruction::Local(i));
                        } else {
                            self.function(handle, name)?;
                            groups += 1;
                            continue;
                        }
                    }
                    Token::Symbol("(") => {
                        self.pending.push(Pending::Group(None, 0));
                        groups += 1;
                        continue;
                    }
                    Token::Symbol(op @ ("-" | "~")) => {
                        self.pending
                            .push(Pending::Operator(if op == "-" { "neg" } else { "inv" }));
                        continue;
                    }
                    Token::Symbol(")")
                        if matches!(self.pending.last(), Some(Pending::Group(Some(_), 0))) =>
                    {
                        let Some(Pending::Group(Some(name), _)) = self.pending.pop() else {
                            return Err(Error::Invalid);
                        };
                        self.instructions.push(Instruction::Invoke(name, 0));
                        groups -= 1;
                    }
                    _ => return Err(Error::Invalid),
                }
                operand = false;
                continue;
            }
            let op = if let Token::Symbol(op) = self.scan.token {
                op
            } else {
                ""
            };
            let priority = precedence(op);
            while let Some(&Pending::Operator(top)) = self.pending.last() {
                if precedence(top) < priority {
                    break;
                }
                self.pending.pop();
                self.instructions.push(Instruction::Calculate(top));
            }
            if priority > 0 {
                self.pending.push(Pending::Operator(op));
                self.scan.bump()?;
                operand = true;
            } else if groups == 0 {
                return Ok(());
            } else {
                let Some(Pending::Group(name, count)) = self.pending.pop() else {
                    return Err(Error::Invalid);
                };
                match self.scan.bump()? {
                    Token::Symbol(")") => {
                        if let Some(name) = name {
                            self.instructions.push(Instruction::Invoke(name, count + 1));
                        }
                        groups -= 1;
                    }
                    Token::Symbol(",") if name.is_some() => {
                        self.pending.push(Pending::Group(name, count + 1));
                        operand = true;
                    }
                    _ => return Err(Error::Invalid),
                }
            }
        }
    }

    fn declare(&mut self, name: &'a str) -> usize {
        let index = self.locals.len();
        self.locals.push(name);
        self.width = self.width.max(self.locals.len());
        index
    }

    fn branch(&mut self, handle: &mut Handle<'_, '_>, repeat: bool) -> Result<(), Error> {
        if self.scopes.len() == 1024 {
            return Err(Error::Capacity {
                resource: super::Resource::Work,
                requested: 1025,
            });
        }
        self.scan.bump()?;
        let start = self.instructions.len();
        self.expression(handle)?;
        self.scan
            .require(Token::Name(if repeat { "do" } else { "then" }))?;
        handle
            .fuel
            .reserve(Cost::CompilerMemory, &mut self.scopes, 1)?;
        self.scopes.push(Scope {
            locals: self.locals.len(),
            guard: self.instructions.len(),
            repeat: repeat.then_some(start),
            alternative: false,
        });
        self.instructions.push(Instruction::Branch(0));
        Ok(())
    }

    fn close(&mut self, alternative: bool) -> Result<(), Error> {
        let mut scope = self.scopes.pop().ok_or(Error::Invalid)?;
        self.locals.truncate(scope.locals);
        if alternative && (scope.repeat.is_some() || scope.alternative) {
            return Err(Error::Invalid);
        }
        if let Some(start) = scope.repeat {
            self.instructions.push(Instruction::Jump(start));
        } else if alternative {
            self.instructions.push(Instruction::Jump(0));
        }
        let end = self.instructions.len();
        self.instructions[scope.guard] = if scope.alternative {
            Instruction::Jump(end)
        } else {
            Instruction::Branch(end)
        };
        if alternative {
            scope.alternative = true;
            scope.guard = end - 1;
            self.scopes.push(scope);
        }
        Ok(())
    }

    // Compile both the initial chunk and its entry before evaluating
    // either. Only the final table constructor binds the opaque handle.
    fn statements(&mut self, handle: &mut Handle<'_, '_>, chunk: bool) -> Result<(), Error> {
        loop {
            handle.fuel.charge(Cost::Compilation, 1)?;
            match self.scan.token {
                Token::Name("return") if chunk && self.scopes.is_empty() => return Ok(()),
                Token::Name("return") if !chunk => {
                    self.scan.bump()?;
                    if !matches!(
                        self.scan.token,
                        Token::Name("end" | "else") | Token::Symbol(";")
                    ) {
                        self.expression(handle)?;
                    }
                    self.instructions.push(Instruction::Return);
                    if self.scan.token == Token::Symbol(";") {
                        self.scan.bump()?;
                    }
                    if !matches!(self.scan.token, Token::Name("end" | "else")) {
                        return Err(Error::Invalid);
                    }
                }
                Token::Name("local") => {
                    self.scan.bump()?;
                    let name = self.scan.identifier()?;
                    self.scan.require(Token::Symbol("="))?;
                    self.expression(handle)?;
                    let index = self.declare(name);
                    self.instructions.push(Instruction::Assign(index));
                }
                Token::Name("while") => self.branch(handle, true)?,
                Token::Name("if") => self.branch(handle, false)?,
                Token::Name("end") if !chunk && self.scopes.is_empty() => return Ok(()),
                Token::Name(name @ ("end" | "else")) => {
                    self.scan.bump()?;
                    self.close(name == "else")?;
                }
                Token::Symbol(";") => {
                    self.scan.bump()?;
                }
                Token::Name(name) => {
                    if let Some(index) = self.lookup(name, handle)? {
                        self.scan.bump()?;
                        self.scan.require(Token::Symbol("="))?;
                        self.expression(handle)?;
                        self.instructions.push(Instruction::Assign(index));
                    } else if matches!(name, "gts" | "byte" | "char") {
                        self.expression(handle)?;
                        if !matches!(self.instructions.last(), Some(Instruction::Invoke(..))) {
                            return Err(Error::Invalid);
                        }
                        self.instructions.push(Instruction::Drop);
                    } else {
                        return Err(Error::Unsupported);
                    }
                }
                _ => return Err(Error::Invalid),
            }
        }
    }

    fn compile(bytes: &'a [u8], handle: &mut Handle<'_, '_>) -> Result<Self, Error> {
        if bytes.starts_with(b"\x1bLua") {
            return Err(Error::Unsupported);
        }
        let source = std::str::from_utf8(bytes).map_err(Error::GuestLuaUtf8)?;
        let mut compiler = Self {
            scan: Scanner {
                source,
                token: Token::End,
            },
            scopes: Vec::new(),
            width: 0,
            locals: Vec::new(),
            pending: Vec::new(),
            instructions: Vec::new(),
        };
        handle.fuel.reserve(
            Cost::CompilerMemory,
            &mut compiler.instructions,
            source.len(),
        )?;
        handle.fuel.reserve(
            Cost::CompilerMemory,
            &mut compiler.pending,
            source.len().min(1025),
        )?;
        handle
            .fuel
            .reserve(Cost::CompilerMemory, &mut compiler.locals, source.len())?;
        compiler.scan.bump()?;
        compiler.statements(handle, true)?;
        let scan = &mut compiler.scan;
        scan.require(Token::Name("return"))?;
        scan.require(Token::Symbol("{"))?;
        let entry = scan.identifier()?;
        scan.require(Token::Symbol("="))?;
        scan.require(Token::Name("function"))?;
        scan.require(Token::Symbol("("))?;
        let name = scan.identifier()?;
        scan.require(Token::Symbol(")"))?;
        let parameter = compiler.declare(name);
        compiler
            .instructions
            .push(Instruction::Enter(entry, parameter));
        compiler.statements(handle, false)?;
        let scan = &mut compiler.scan;
        scan.require(Token::Name("end"))?;
        if matches!(scan.token, Token::Symbol("," | ";")) {
            scan.bump()?;
        }
        scan.require(Token::Symbol("}"))?;
        if scan.token == Token::Symbol(";") {
            scan.bump()?;
        }
        scan.require(Token::End)?;
        Ok(compiler)
    }
}

#[derive(Clone, Copy)]
enum Data {
    Logical(bool),
    Handle,
    Int(i64),
    String(usize),
}

// Clear the payload as well as the discriminant when wiping a slot.
impl Default for Data {
    fn default() -> Self {
        Self::Int(0)
    }
}

impl Data {
    fn integer(self) -> Result<i64, Error> {
        if let Self::Int(value) = self {
            Ok(value)
        } else {
            Err(Error::Trap)
        }
    }

    fn bytes(self, strings: &[Plain]) -> Result<&[u8], Error> {
        let Self::String(index) = self else {
            return Err(Error::Trap);
        };
        strings.get(index).map(AsRef::as_ref).ok_or(Error::Trap)
    }
}

pub(in crate::v2::state) fn calculate(op: &str, a: i64, b: i64) -> Result<i64, Error> {
    let result = match op {
        "neg" => b.wrapping_neg(),
        "inv" => !b,
        "+" => a.wrapping_add(b),
        "-" => a.wrapping_sub(b),
        "*" => a.wrapping_mul(b),
        "//" | "%" => {
            if b == 0 {
                return Err(Error::Trap);
            }
            let q = a.wrapping_div(b);
            let r = a.wrapping_rem(b);
            let adjust = r != 0 && (r < 0) != (b < 0);
            if op == "//" {
                q.wrapping_sub(i64::from(adjust))
            } else if adjust {
                r.wrapping_add(b)
            } else {
                r
            }
        }
        "&" => a & b,
        "|" => a | b,
        "~" => a ^ b,
        "<<" | ">>" => {
            let count = b.unsigned_abs();
            if count >= 64 {
                0
            } else if (op == "<<") == (b >= 0) {
                a << count
            } else {
                i64::from_ne_bytes((u64::from_ne_bytes(a.to_ne_bytes()) >> count).to_ne_bytes())
            }
        }
        _ => return Err(Error::Invalid),
    };
    Ok(result)
}

fn invoke(
    handle: &mut Handle<'_, '_>,
    name: &str,
    args: &[Data],
    strings: &mut Vec<Plain>,
) -> Result<Data, Error> {
    handle.fuel.charge(Cost::Calls, 1)?;
    let result = match name {
        "char" => {
            if !(1..=255).contains(&args.len()) {
                return Err(Error::Trap);
            }
            let mut result = Plain(Vec::new());
            handle
                .fuel
                .reserve(Cost::Memory, &mut result.0, args.len())?;
            for &arg in args {
                result
                    .0
                    .push(u8::try_from(arg.integer()?).map_err(|_| Error::Trap)?);
            }
            result
        }
        "byte" => {
            let [value, index] = args else {
                return Err(Error::Trap);
            };
            let at = usize::try_from(index.integer()?)
                .map_err(|_| Error::Trap)?
                .checked_sub(1)
                .ok_or(Error::Trap)?;
            let byte = value.bytes(strings)?.get(at).ok_or(Error::Trap)?;
            handle.fuel.charge(Cost::Memory, 1)?;
            return Ok(Data::Int(i64::from(*byte)));
        }
        _ => {
            let [Data::Handle, rest @ ..] = args else {
                return Err(Error::Trap);
            };
            let (values, payload) = if matches!(name, "write" | "output" | "effect") {
                let (payload, index) = rest.split_last().ok_or(Error::Trap)?;
                (index, Some(payload.bytes(strings)?))
            } else {
                (rest, None)
            };
            let mut indices = [0; 3];
            let params = indices.get_mut(..values.len()).ok_or(Error::Trap)?;
            for (slot, value) in params.iter_mut().zip(values) {
                *slot = u32::try_from(value.integer()?).map_err(|_| Error::Trap)?;
            }
            if let Some(bytes) = payload {
                handle.write(name, params, bytes)?;
                return Ok(Data::Int(
                    i64::try_from(bytes.len()).map_err(|_| Error::Overflow)?,
                ));
            }
            handle.read(name, params, 65_536)?
        }
    };
    let index = strings.len();
    handle.fuel.reserve(Cost::Memory, strings, 1)?;
    strings.push(result);
    Ok(Data::String(index))
}

struct Stack(Vec<Data>);

impl Drop for Stack {
    fn drop(&mut self) {
        purrdf_hash::wipe_secret(&mut self.0);
    }
}

fn compare(
    op: &str,
    left: Data,
    right: Data,
    strings: &[Plain],
    handle: &mut Handle<'_, '_>,
) -> Result<bool, Error> {
    if op == "==" || op == "~=" {
        let equal = match (left, right) {
            (Data::Handle, Data::Handle) => true,
            (Data::Int(a), Data::Int(b)) => a == b,
            (Data::Logical(a), Data::Logical(b)) => a == b,
            (Data::String(_), Data::String(_)) => {
                let a = left.bytes(strings)?;
                let b = right.bytes(strings)?;
                handle
                    .fuel
                    .meter
                    .debit(super::Resource::Work, a.len().min(b.len()) as u64)?;
                a == b
            }
            _ => false,
        };
        return Ok(equal == (op == "=="));
    }
    let a = left.integer()?;
    let b = right.integer()?;
    Ok(match op {
        "<" => a < b,
        ">" => a > b,
        "<=" => a <= b,
        ">=" => a >= b,
        _ => return Err(Error::Invalid),
    })
}

pub(super) fn run(bytes: &[u8], handle: &mut Handle<'_, '_>) -> Result<i64, Error> {
    let program = Compiler::compile(bytes, handle)?;
    let mut locals = Stack(Vec::new());
    let mut stack = Stack(Vec::new());
    let mut strings = Vec::new();
    let total = program.instructions.len();
    handle
        .fuel
        .reserve(Cost::Memory, &mut locals.0, program.width)?;
    locals.0.resize(program.width, Data::default());
    handle.fuel.reserve(Cost::Memory, &mut stack.0, total)?;
    let stack = &mut stack.0;
    let mut pc = 0;
    while let Some(&instruction) = program.instructions.get(pc) {
        handle.fuel.charge(Cost::Instructions, 1)?;
        pc += 1;
        match instruction {
            Instruction::Enter(entry, index) => {
                // Table creation, closure, binding and return finish the
                // initial chunk before the entry receives its argument.
                for _ in 0..3 {
                    handle.fuel.charge(Cost::Instructions, 1)?;
                }
                if entry != handle.operation.entry {
                    return Err(Error::InvalidResult);
                }
                #[cfg(test)]
                super::ENTRY_CALLS.set(super::ENTRY_CALLS.get() + 1);
                locals.0[index] = Data::Handle;
            }
            Instruction::Literal(n) => stack.push(Data::Int(n)),
            Instruction::Logical(b) => stack.push(Data::Logical(b)),
            Instruction::Local(i) => stack.push(*locals.0.get(i).ok_or(Error::Invalid)?),
            Instruction::Assign(i) => locals.0[i] = super::take(stack)?,
            Instruction::Drop => {
                super::take(stack)?;
            }
            Instruction::Jump(target) => pc = target,
            Instruction::Branch(target) => {
                if matches!(super::take(stack)?, Data::Logical(false)) {
                    pc = target;
                }
            }
            Instruction::Calculate(op @ ("==" | "~=" | "<" | ">" | "<=" | ">=")) => {
                let right = super::take(stack)?;
                let left = super::take(stack)?;
                stack.push(Data::Logical(compare(op, left, right, &strings, handle)?));
            }
            Instruction::Calculate(op) => {
                let right = super::take(stack)?.integer()?;
                let left = if matches!(op, "neg" | "inv") {
                    0
                } else {
                    super::take(stack)?.integer()?
                };
                stack.push(Data::Int(calculate(op, left, right)?));
            }
            Instruction::Invoke(name, count) => {
                let start = stack.len().checked_sub(count).ok_or(Error::Invalid)?;
                let value = invoke(handle, name, &stack[start..], &mut strings)?;
                super::discard(stack, start)?;
                stack.push(value);
            }
            Instruction::Return => {
                let [Data::Int(status)] = stack.as_slice() else {
                    return Err(Error::InvalidResult);
                };
                return Ok(*status);
            }
        }
    }
    Err(Error::InvalidResult)
}

#[test]
fn lua_integer_floor_division_wrapping_and_reversed_shifts() {
    assert_eq!(calculate("//", -7, 3).unwrap(), -3);
    assert_eq!(calculate("%", -7, 3).unwrap(), 2);
    assert_eq!(calculate("//", i64::MIN, -1).unwrap(), i64::MIN);
    assert_eq!(calculate("%", i64::MIN, -1).unwrap(), 0);
    assert!(matches!(calculate("//", 7, 0), Err(Error::Trap)));
    assert_eq!(calculate("<<", 1, 64).unwrap(), 0);
    assert_eq!(calculate("<<", 2, -1).unwrap(), 1);
    assert_eq!(calculate(">>", -1, 1).unwrap(), i64::MAX);
    assert_eq!(calculate("+", i64::MAX, 1).unwrap(), i64::MIN);
}
