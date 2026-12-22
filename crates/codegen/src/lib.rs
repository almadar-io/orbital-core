//! The browser's compiled tier (P-039 phase 2, G-CROSS-1212): a typed step module whose values are numbers, booleans,
//! records and lists of those, compiled to a WebAssembly module of the island contract
//! (`orbital_core_base::ir::step::island`). A shape pass gives every value its machine shape, tracking the run-time
//! int or float tag of each number; the code pass then writes each step function as a wasm function. The island
//! answers what the step engine answers or traps, and the kernel then evaluates the expression itself; what this
//! pass cannot prove exact is refused, never approximated.

pub mod policy;

/// The version of this emitter (crate version plus a digest of its source): an island written by another build is not
/// trusted, so a cache keyed on it never serves a module an older emitter wrote.
pub const VERSION: &str = concat!(env!("CARGO_PKG_VERSION"), "+", env!("ORBITAL_CODEGEN_SOURCE"));

use std::collections::HashMap;

use orbital_core_base::ir::layout::PathStep;
use orbital_core_base::ir::step::island::{call_machines_for, IslandCall, IslandInput, Machine, ANSWER, INPUTS};
use orbital_core_base::language::registry::operator_id;
use orbital_core_base::ir::step::{Arg, Op, SiteOperand, StepFunction, StepModule, Terminator, ValueId};
use orbital_core_base::ir::OirType;
use wasm_encoder::{
    BlockType, CodeSection, ConstExpr, DataCountSection, DataSection, EntityType, ExportKind, ExportSection, Function,
    FunctionSection, GlobalSection, GlobalType, ImportSection, Instruction, MemArg, MemorySection,
    MemoryType, Module, TypeSection, ValType,
};

#[derive(Debug, Clone, PartialEq)]
pub struct Island {
    pub wasm: Vec<u8>,
    pub inputs: Vec<IslandInput>,
    pub output: Machine,
    pub calls: Vec<IslandCall>,
}

pub type Refused = String;


/// The island of `module`, whose values carry the check's types; `named` resolves a declared type name.
pub fn compile_island(
    module: &StepModule,
    named: &dyn Fn(&str) -> Option<OirType>,
) -> Result<Island, Refused> {
    let mut shapes = Shapes {
        module,
        named,
        values: vec![HashMap::new(); module.functions.len()],
        params: vec![Vec::new(); module.functions.len()],
        results: vec![Shape::Bottom; module.functions.len()],
        inputs: Vec::new(),
        reads: HashMap::new(),
        inferred: vec![false; module.functions.len()],
        narrows: vec![Vec::new(); module.functions.len()],
        host_calls: false,
    };
    let result = shapes.function(0, Vec::new())?;
    let output = held(&result)?;
    let (wasm, calls) = Gen::module(&shapes, &result)?;
    Ok(Island {
        wasm,
        inputs: shapes.inputs,
        output,
        calls,
    })
}

#[derive(Debug, Clone, PartialEq)]
enum Shape {
    /// No value reaches here yet.
    Bottom,
    Null,
    /// A number that is a float on every run.
    Float,
    /// A number whose tag is known only at run time.
    Num,
    Bool,
    /// A literal string, read only by the operator it is written for.
    Text(String),
    /// A string known only at run time: its bytes' address and length.
    Str,
    Record(Vec<(String, Shape)>),
    /// Records of different fields met here; only the fields all of them have are read, and it never leaves.
    View(Vec<(String, Shape)>),
    List(Box<Shape>),
    Opt(Box<Shape>),
}

fn optional(shape: Shape) -> Shape {
    match shape {
        Shape::Null | Shape::Opt(_) => shape,
        other => Shape::Opt(Box::new(other)),
    }
}

fn join(a: &Shape, b: &Shape) -> Result<Shape, Refused> {
    Ok(match (a, b) {
        _ if a == b => a.clone(),
        (Shape::Bottom, other) | (other, Shape::Bottom) => other.clone(),
        (Shape::Null, other) | (other, Shape::Null) => optional(other.clone()),
        (Shape::Opt(x), Shape::Opt(y)) => optional(join(x, y)?),
        (Shape::Opt(x), y) | (y, Shape::Opt(x)) => optional(join(x, y)?),
        (Shape::Float | Shape::Num, Shape::Float | Shape::Num) => Shape::Num,
        (Shape::Record(x), Shape::Record(y))
            if x.len() == y.len() && x.iter().zip(y).all(|((m, _), (n, _))| m == n) =>
        {
            Shape::Record(
                x.iter()
                    .zip(y)
                    .map(|((name, s), (_, t))| Ok((name.clone(), join(s, t)?)))
                    .collect::<Result<_, Refused>>()?,
            )
        }
        (Shape::Record(x) | Shape::View(x), Shape::Record(y) | Shape::View(y)) => Shape::View(
            x.iter()
                .filter_map(|(name, s)| {
                    y.iter()
                        .find(|(n, _)| n == name)
                        .map(|(_, t)| Ok((name.clone(), join(s, t)?)))
                })
                .collect::<Result<_, Refused>>()?,
        ),
        (Shape::List(x), Shape::List(y)) => {
            let joined = join(x, y)?;
            let held =
                |s: &Shape| matches!(s, Shape::Bottom) || memory(s).ok() == memory(&joined).ok();
            if !(held(x) && held(y)) {
                return Err(format!("lists of {x:?} and {y:?} are held differently"));
            }
            Shape::List(Box::new(joined))
        }
        _ => return Err(format!("no common shape for {a:?} and {b:?}")),
    })
}

/// How a value of `shape` sits in memory: every number is tagged there.
fn memory(shape: &Shape) -> Result<Machine, Refused> {
    Ok(match shape {
        Shape::Float | Shape::Num | Shape::Bottom => Machine::Num,
        Shape::Bool => Machine::Bool,
        Shape::Null => Machine::Optional {
            inner: Box::new(Machine::Num),
        },
        Shape::Record(fields) => Machine::Record {
            fields: fields
                .iter()
                .map(|(name, s)| Ok((name.clone(), memory(s)?)))
                .collect::<Result<_, Refused>>()?,
        },
        Shape::List(of) => Machine::List {
            of: Box::new(memory(of)?),
        },
        Shape::Opt(inner) => Machine::Optional {
            inner: Box::new(memory(inner)?),
        },
        Shape::Str => Machine::Text,
        Shape::Text(_) => {
            return Err("a string literal has no run-time form; only a read string does".to_string())
        }
        Shape::View(_) => {
            return Err("records of different fields would leave the island".to_string())
        }
    })
}

/// Whether a value of `shape` can point into the heap; one that cannot lets everything allocated to make it go.
fn holds_list(shape: &Shape) -> bool {
    match shape {
        Shape::List(_) => true,
        Shape::Record(fields) | Shape::View(fields) => fields.iter().any(|(_, s)| holds_list(s)),
        Shape::Opt(inner) => holds_list(inner),
        _ => false,
    }
}

fn shape_of(machine: &Machine) -> Result<Shape, Refused> {
    Ok(match machine {
        Machine::Float => Shape::Float,
        Machine::Num => Shape::Num,
        Machine::Bool => Shape::Bool,
        Machine::Record { fields } => Shape::Record(
            fields
                .iter()
                .map(|(n, m)| Ok((n.clone(), shape_of(m)?)))
                .collect::<Result<_, Refused>>()?,
        ),
        Machine::List { of } => Shape::List(Box::new(shape_of(of)?)),
        Machine::Optional { inner } => optional(shape_of(inner)?),
        Machine::Text => Shape::Str,
    })
}

/// A record's fields in the order every host holds a record literal: the shipped program is written with its keys
/// sorted, so an island takes and answers its records that way.
fn by_name<T>(mut fields: Vec<(String, T)>) -> Vec<(String, T)> {
    fields.sort_by(|a, b| a.0.cmp(&b.0));
    fields
}

fn machine_of(
    ty: &OirType,
    named: &dyn Fn(&str) -> Option<OirType>,
    depth: u32,
) -> Result<Machine, Refused> {
    if depth > 32 {
        return Err("a type nests too deep".to_string());
    }
    Ok(match ty {
        OirType::Number
        | OirType::Integer
        | OirType::Money
        | OirType::Instant
        | OirType::Sized { .. } => Machine::Num,
        OirType::Boolean => Machine::Bool,
        OirType::String => Machine::Text,
        OirType::Array { inner } => Machine::List {
            of: Box::new(machine_of(inner, named, depth + 1)?),
        },
        OirType::Optional { inner } => Machine::Optional {
            inner: Box::new(machine_of(inner, named, depth + 1)?),
        },
        OirType::Struct {
            fields,
            additional: None,
        } => Machine::Record {
            fields: by_name(
                fields
                    .iter()
                    .map(|field| {
                        if !field.required {
                            return Err(format!("field {} may be absent", field.name));
                        }
                        Ok((
                            field.name.clone(),
                            machine_of(&field.field_type, named, depth + 1)?,
                        ))
                    })
                    .collect::<Result<_, Refused>>()?,
            ),
        },
        OirType::TypeRef { name } | OirType::Reference { entity: name } => machine_of(
            &named(name).ok_or_else(|| format!("no type {name}"))?,
            named,
            depth + 1,
        )?,
        other => return Err(format!("it reads a {other:?} value; only numbers, booleans and lists or records of them compile")),
    })
}

/// A number operand, after a value that may be null is required present.
fn numeric(shape: &Shape) -> Result<Shape, Refused> {
    match shape {
        Shape::Float | Shape::Num => Ok(shape.clone()),
        Shape::Opt(inner) if matches!(**inner, Shape::Float | Shape::Num) => Ok((**inner).clone()),
        other => Err(format!("{other:?} is not a number")),
    }
}

fn present(shape: &Shape) -> &Shape {
    match shape {
        Shape::Opt(inner) => inner,
        other => other,
    }
}

fn field<'s>(shape: &'s Shape, name: &str) -> Option<&'s Shape> {
    match present(shape) {
        Shape::Record(fields) | Shape::View(fields) => {
            fields.iter().find(|(n, _)| n == name).map(|(_, s)| s)
        }
        _ => None,
    }
}

fn view_lacks(shape: &Shape, name: &str) -> bool {
    matches!(present(shape), Shape::View(_)) && field(shape, name).is_none()
}

/// An operand read for its number fields `names`; a vector operand reads `z` only when it has one.
fn number_fields(shape: &Shape, names: &[&str]) -> Result<(), Refused> {
    for name in names {
        if view_lacks(shape, name) {
            return Err(format!("{name} is read where only some records have it"));
        }
        numeric(field(shape, name).ok_or_else(|| format!("no field {name} in {shape:?}"))?)?;
    }
    Ok(())
}

fn flat_vector() -> Shape {
    Shape::Record(vec![
        ("x".to_string(), Shape::Float),
        ("y".to_string(), Shape::Float),
    ])
}

struct Shapes<'m> {
    module: &'m StepModule,
    named: &'m dyn Fn(&str) -> Option<OirType>,
    values: Vec<HashMap<u32, Shape>>,
    params: Vec<Vec<Shape>>,
    results: Vec<Shape>,
    inputs: Vec<IslandInput>,
    reads: HashMap<(usize, u32), usize>,
    inferred: Vec<bool>,
    /// Per function and block: the values a dominating `IsNull` branch proved present there.
    narrows: Vec<Vec<Vec<(u32, Shape)>>>,
    /// Whether any call goes to the kernel (`kernel.call`); only then is it imported.
    host_calls: bool,
}

impl Shapes<'_> {
    fn function(&mut self, f: usize, params: Vec<Shape>) -> Result<Shape, Refused> {
        let module = self.module;
        let function = &module.functions[f];
        if params.len() != function.params.len() {
            return Err(format!(
                "fn{f} takes {} values, given {}",
                function.params.len(),
                params.len()
            ));
        }
        let mut values = HashMap::new();
        for ((_, id), shape) in function.params.iter().zip(&params) {
            values.insert(id.0, shape.clone());
        }
        let mut block_params: Vec<Vec<Shape>> = function
            .blocks
            .iter()
            .map(|block| vec![Shape::Bottom; block.params.len()])
            .collect();
        let mut reached = vec![false; function.blocks.len()];
        reached[0] = true;
        let mut narrows: Vec<Vec<(u32, Shape)>> = vec![Vec::new(); function.blocks.len()];
        let mut result = Shape::Bottom;
        for _ in 0..=function.blocks.len() + 1 {
            let mut changed = false;
            result = Shape::Bottom;
            for (index, block) in function.blocks.iter().enumerate() {
                if !reached[index] {
                    continue;
                }
                for ((id, _), shape) in block.params.iter().zip(&block_params[index]) {
                    values.insert(id.0, shape.clone());
                }
                let saved: Vec<(u32, Option<Shape>)> = narrows[index]
                    .iter()
                    .map(|(id, shape)| (*id, values.insert(*id, shape.clone())))
                    .collect();
                for inst in &block.insts {
                    let shape = self
                        .inst(f, &values, inst.result, &inst.op)
                        .map_err(|e| format!("fn{f} %{}: {e}", inst.result.0))?;
                    values.insert(inst.result.0, shape);
                }
                match &block.terminator {
                    Terminator::Jump { to, args } => {
                        let to = to.0 as usize;
                        for (k, arg) in args.iter().enumerate() {
                            let joined = join(&block_params[to][k], &value(&values, arg.value)?)
                                .map_err(|e| format!("fn{f} block {to} param {k}: {e}"))?;
                            if joined != block_params[to][k] {
                                block_params[to][k] = joined;
                                changed = true;
                            }
                        }
                        changed |= !std::mem::replace(&mut reached[to], true);
                    }
                    Terminator::Branch {
                        condition,
                        then,
                        otherwise,
                    } => {
                        let mut proved = narrows[index].clone();
                        narrows[then.0 as usize] = proved.clone();
                        let tested = block
                            .insts
                            .iter()
                            .find(|inst| inst.result == *condition)
                            .and_then(|inst| match &inst.op {
                                Op::IsNull { value: tested } => Some(*tested),
                                _ => None,
                            });
                        if let Some(tested) = tested {
                            if let Some(Shape::Opt(inner)) = values.get(&tested.0) {
                                proved.retain(|(id, _)| *id != tested.0);
                                proved.push((tested.0, (**inner).clone()));
                            }
                        }
                        if narrows[otherwise.0 as usize] != proved {
                            narrows[otherwise.0 as usize] = proved;
                            changed = true;
                        }
                        changed |= !std::mem::replace(&mut reached[then.0 as usize], true);
                        changed |= !std::mem::replace(&mut reached[otherwise.0 as usize], true);
                    }
                    Terminator::Return { value: arg } => {
                        result = join(&result, &value(&values, arg.value)?)
                            .map_err(|e| format!("fn{f} return: {e}"))?
                    }
                }
                for (id, old) in saved.into_iter().rev() {
                    match old {
                        Some(shape) => values.insert(id, shape),
                        None => values.remove(&id),
                    };
                }
            }
            if !changed {
                break;
            }
        }
        self.values[f] = values;
        self.narrows[f] = narrows;
        self.inferred[f] = true;
        self.params[f] = params;
        self.results[f] = result.clone();
        Ok(result)
    }

    fn inst(
        &mut self,
        f: usize,
        values: &HashMap<u32, Shape>,
        result: ValueId,
        op: &Op,
    ) -> Result<Shape, Refused> {
        let v = |id: ValueId| value(values, id);
        Ok(match op {
            Op::Null => Shape::Null,
            Op::Bool { .. } => Shape::Bool,
            Op::Number { .. } => Shape::Float,
            Op::Text { value } => Shape::Text(value.clone()),
            Op::Read { root, steps } => {
                let at = match self
                    .inputs
                    .iter()
                    .position(|input| input.root == *root && input.steps == *steps)
                {
                    Some(at) => at,
                    None => {
                        let ty = self.module.functions[f]
                            .types
                            .get(&result.0)
                            .ok_or_else(|| format!("the read of {root:?} {steps:?} has no type"))?;
                        let machine = machine_of(ty, self.named, 0)?;
                        self.inputs.push(IslandInput {
                            root: root.clone(),
                            steps: steps.clone(),
                            machine,
                        });
                        self.inputs.len() - 1
                    }
                };
                self.reads.insert((f, result.0), at);
                shape_of(&self.inputs[at].machine)?
            }
            Op::Path { base, steps } => {
                let mut at = v(*base)?;
                for step in steps {
                    let PathStep::Key { key } = step else {
                        return Err(format!("a path step {step:?}"));
                    };
                    if view_lacks(&at, key) {
                        return Err(format!("{key} is read where only some records have it"));
                    }
                    at = match &at {
                        Shape::Null => Shape::Null,
                        Shape::Record(_) | Shape::View(_) => {
                            field(&at, key).cloned().unwrap_or(Shape::Null)
                        }
                        Shape::Opt(inner)
                            if matches!(**inner, Shape::Record(_) | Shape::View(_)) =>
                        {
                            optional(field(&at, key).cloned().unwrap_or(Shape::Null))
                        }
                        other => return Err(format!("a path into {other:?}")),
                    };
                }
                at
            }
            Op::Box { value } => v(*value)?,
            Op::Truth { .. } | Op::IsNull { .. } => Shape::Bool,
            Op::Call { operator, args } => {
                let args = args
                    .iter()
                    .map(|arg| v(arg.value))
                    .collect::<Result<Vec<_>, _>>()?;
                match route(operator, &args)? {
                    Route::Lowered(_, shape) => shape,
                    Route::Called(shape) => {
                        self.host_calls = true;
                        shape
                    }
                }
            }
            Op::SiteCall { operator, operands } => {
                self.site(f, values, result, operator, operands)?
            }
            Op::List { items } => {
                let mut of = Shape::Bottom;
                for item in items {
                    of = join(&of, &v(item.value)?)?;
                }
                memory(&of)?;
                Shape::List(Box::new(of))
            }
            Op::Record { fields } => Shape::Record(by_name(
                fields
                    .iter()
                    .map(|(name, arg)| Ok((name.clone(), v(arg.value)?)))
                    .collect::<Result<_, Refused>>()?,
            )),
            Op::Effect { .. } | Op::HostEffect { .. } | Op::Closure { .. } => {
                return Err("an effect or a function value has no compiled form".to_string())
            }
        })
    }

    fn callee(
        &self,
        values: &HashMap<u32, Shape>,
        operand: &SiteOperand,
    ) -> Result<(usize, usize, Vec<Shape>), Refused> {
        let SiteOperand::Callable { function, captures } = operand else {
            return Err("a site operand that is not a function".to_string());
        };
        let f = *function as usize;
        let callee = &self.module.functions[f];
        let own = callee.params.len() - callee.captures as usize;
        let captured = captures
            .iter()
            .map(|arg| value(values, arg.value))
            .collect::<Result<Vec<_>, _>>()?;
        Ok((f, own, captured))
    }

    fn site(
        &mut self,
        f: usize,
        values: &HashMap<u32, Shape>,
        result: ValueId,
        operator: &str,
        operands: &[SiteOperand],
    ) -> Result<Shape, Refused> {
        let operand = |k: usize| match operands.get(k) {
            Some(SiteOperand::Value { arg, .. }) => value(values, arg.value),
            _ => Err(format!("{operator}: operand {k} is not a value")),
        };
        let element = |shape: &Shape| match present(shape) {
            Shape::List(of) if **of != Shape::Bottom => Ok((**of).clone()),
            other => Err(format!("{operator}: {other:?} is not a list of values")),
        };
        let Some(site) = Site::of(operator, operands.len()) else {
            return Err(format!("no compiled form: {operator}"));
        };
        match site {
            Site::Map => {
                let item = element(&operand(0)?)?;
                let (callee, own, captured) = self.callee(values, &operands[1])?;
                let mut params = match own {
                    1 => vec![item],
                    2 => vec![item, Shape::Num],
                    _ => return Err(format!("{operator}: a function of {own} parameters")),
                };
                params.extend(captured);
                let answer = self.function(callee, params)?;
                memory(&answer)?;
                Ok(Shape::List(Box::new(answer)))
            }
            Site::Scan(scan) => {
                let item = element(&operand(0)?)?;
                let (callee, own, captured) = self.callee(values, &operands[1])?;
                let mut params = match own {
                    1 => vec![item.clone()],
                    2 => vec![item.clone(), Shape::Num],
                    _ => return Err(format!("{operator}: a function of {own} parameters")),
                };
                params.extend(captured);
                if self.function(callee, params)? != Shape::Bool {
                    return Err(format!("{operator}: a predicate that does not always answer a boolean"));
                }
                Ok(match scan {
                    Scan::Filter | Scan::Reject => Shape::List(Box::new(item)),
                    Scan::Count | Scan::FindIndex => Shape::Num,
                    Scan::Find => optional(item),
                    Scan::Any | Scan::All => Shape::Bool,
                })
            }
            Site::Reduce { chunked } => {
                let item = element(&operand(0)?)?;
                let (callee, own, captured) = self.callee(values, &operands[2])?;
                if own != 2 {
                    return Err(format!("{operator}: a function of {own} parameters"));
                }
                let mut acc = if chunked {
                    join(&operand(1)?, &item)?
                } else {
                    operand(1)?
                };
                for _ in 0..16 {
                    let second = if chunked { acc.clone() } else { item.clone() };
                    let mut params = vec![acc.clone(), second];
                    params.extend(captured.iter().cloned());
                    let answer = self.function(callee, params)?;
                    let next = join(&acc, &answer)?;
                    if next == acc {
                        memory(&acc)?;
                        return Ok(acc);
                    }
                    acc = next;
                }
                Err(format!("{operator}: the accumulator has no settled shape"))
            }
            Site::ObjectGet => {
                let (Shape::Record(_) | Shape::Opt(_), Shape::Text(key)) =
                    (operand(0)?, operand(1)?)
                else {
                    return Err("object/get: a record and a written key".to_string());
                };
                Ok(field(&operand(0)?, &key).cloned().unwrap_or(Shape::Null))
            }
            Site::As => {
                let cast = operand(0)?;
                let target = self.module.functions[f]
                    .types
                    .get(&result.0)
                    .ok_or("as: no target type")?;
                let target = match target {
                    OirType::Optional { inner } => &**inner,
                    other => other,
                };
                let Machine::Record { fields } = machine_of(target, self.named, 0)? else {
                    return Err("as: a target that is not a record".to_string());
                };
                let Shape::Record(have) = &cast else {
                    return Err("as: a value that is not a record".to_string());
                };
                let fits = have.len() == fields.len()
                    && have.iter().zip(&fields).all(|((n, s), (m, machine))| {
                        n == m
                            && *machine == Machine::Num
                            && numeric(s).is_ok()
                            && !matches!(s, Shape::Opt(_))
                    });
                if !fits {
                    return Err("as: the value's shape is not the target's".to_string());
                }
                Ok(cast)
            }
        }
    }
}

fn value(values: &HashMap<u32, Shape>, id: ValueId) -> Result<Shape, Refused> {
    values
        .get(&id.0)
        .cloned()
        .ok_or_else(|| format!("%{} is not yet known", id.0))
}

/// An operator the emitter lowers itself. Inference and emission both match on this, never on the name.
#[derive(Debug, Clone, Copy)]
enum Native {
    Arith(Arith),
    Div,
    Compare(Compare),
    Extreme(Extreme),
    Sqrt,
    Pow,
    Clamp,
    Vector(VectorOp),
    Length { root: bool },
    CircleOverlap,
    PointInRect,
    Nth,
    Fold(Fold),
    Range,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Arith {
    Add,
    Mul,
    Sub,
}

#[derive(Debug, Clone, Copy)]
enum Compare {
    Ge,
    Gt,
    Le,
    Lt,
}

#[derive(Debug, Clone, Copy)]
enum Extreme {
    Max,
    Min,
}

#[derive(Debug, Clone, Copy)]
enum VectorOp {
    Add,
    Sub,
    Scale,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Fold {
    Sum,
    Min,
    Max,
    Avg,
}

impl Native {
    fn of(operator: &str, arity: usize) -> Option<Native> {
        Some(match (operator, arity) {
            ("+", 1..) => Native::Arith(Arith::Add),
            ("*", 1..) => Native::Arith(Arith::Mul),
            ("-", 1..) => Native::Arith(Arith::Sub),
            ("/", 2) => Native::Div,
            (">=", 2) => Native::Compare(Compare::Ge),
            (">", 2) => Native::Compare(Compare::Gt),
            ("<=", 2) => Native::Compare(Compare::Le),
            ("<", 2) => Native::Compare(Compare::Lt),
            ("math/max", 1..) => Native::Extreme(Extreme::Max),
            ("math/min", 1..) => Native::Extreme(Extreme::Min),
            ("math/sqrt", 1) => Native::Sqrt,
            ("math/pow", 2) => Native::Pow,
            ("math/clamp", 3) => Native::Clamp,
            ("vec/add", 2) => Native::Vector(VectorOp::Add),
            ("vec/sub", 2) => Native::Vector(VectorOp::Sub),
            ("vec/scale", 2) => Native::Vector(VectorOp::Scale),
            ("vec/length", 1) => Native::Length { root: true },
            ("vec/length-sq", 1) => Native::Length { root: false },
            ("geo/circle-overlap", 2) => Native::CircleOverlap,
            ("geo/point-in-rect", 2) => Native::PointInRect,
            ("array/nth", 2) => Native::Nth,
            ("array/sum", 1) => Native::Fold(Fold::Sum),
            ("array/min", 1) => Native::Fold(Fold::Min),
            ("array/max", 1) => Native::Fold(Fold::Max),
            ("array/avg", 1) => Native::Fold(Fold::Avg),
            ("array/range", 2) => Native::Range,
            _ => return None,
        })
    }

    /// The answer's shape; `None` when these shapes are called through the kernel instead.
    fn shape(self, operator: &str, args: &[Shape]) -> Result<Option<Shape>, Refused> {
        let numbers = || args.iter().map(numeric).collect::<Result<Vec<_>, _>>();
        let any_float = |ns: &[Shape]| ns.contains(&Shape::Float);
        let flat = || {
            if field(&args[0], "z").is_some() || matches!(present(&args[0]), Shape::View(_)) {
                return Err(format!("{operator} of a vector that may have z"));
            }
            number_fields(&args[0], &["x", "y"])
        };
        Ok(Some(match self {
            Native::Arith(_) => {
                let ns = numbers()?;
                if any_float(&ns) {
                    Shape::Float
                } else {
                    Shape::Num
                }
            }
            Native::Div => {
                numbers()?;
                Shape::Opt(Box::new(Shape::Float))
            }
            Native::Compare(_) => {
                numbers()?;
                Shape::Bool
            }
            Native::Extreme(_) => {
                if numbers()?.iter().any(|s| *s != Shape::Float) {
                    return Err(format!("{operator} of a number that may be an int"));
                }
                Shape::Opt(Box::new(Shape::Float))
            }
            Native::Sqrt | Native::Pow => {
                numbers()?;
                Shape::Opt(Box::new(Shape::Float))
            }
            Native::Clamp => {
                if any_float(&numbers()?) {
                    Shape::Float
                } else {
                    Shape::Num
                }
            }
            Native::Vector(op) => {
                flat()?;
                match op {
                    VectorOp::Scale => {
                        numeric(&args[1])?;
                    }
                    VectorOp::Add | VectorOp::Sub => number_fields(&args[1], &["x", "y"])?,
                }
                flat_vector()
            }
            Native::Length { .. } => {
                flat()?;
                Shape::Float
            }
            Native::CircleOverlap => {
                number_fields(&args[0], &["x", "y", "r"])?;
                number_fields(&args[1], &["x", "y", "r"])?;
                Shape::Bool
            }
            Native::PointInRect => {
                number_fields(&args[0], &["x", "y"])?;
                number_fields(&args[1], &["x", "y", "w", "h"])?;
                Shape::Bool
            }
            Native::Nth => {
                numeric(&args[1])?;
                match present(&args[0]) {
                    Shape::List(of) => optional((**of).clone()),
                    other => return Err(format!("array/nth of {other:?}")),
                }
            }
            Native::Fold(fold) => match present(&args[0]) {
                Shape::List(of) if matches!(**of, Shape::Num | Shape::Float) => {
                    if fold == Fold::Sum {
                        Shape::Num
                    } else {
                        Shape::Opt(Box::new(Shape::Num))
                    }
                }
                _ => return Ok(None),
            },
            Native::Range => {
                let ns = numbers()?;
                if !any_float(&ns) {
                    return Err("array/range whose ends may both be ints".to_string());
                }
                Shape::List(Box::new(Shape::Float))
            }
        }))
    }
}

/// An operator that takes a function or a written value as an operand, lowered at its site.
#[derive(Debug, Clone, Copy)]
enum Site {
    Map,
    Scan(Scan),
    Reduce { chunked: bool },
    ObjectGet,
    As,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Scan {
    Filter,
    Reject,
    Count,
    Any,
    All,
    Find,
    FindIndex,
}

impl Site {
    fn of(operator: &str, arity: usize) -> Option<Site> {
        Some(match (operator, arity) {
            ("array/map" | "array/pmap", 2) => Site::Map,
            ("array/filter", 2) => Site::Scan(Scan::Filter),
            ("array/reject", 2) => Site::Scan(Scan::Reject),
            ("array/count", 2) => Site::Scan(Scan::Count),
            ("array/some", 2) => Site::Scan(Scan::Any),
            ("array/every", 2) => Site::Scan(Scan::All),
            ("array/find", 2) => Site::Scan(Scan::Find),
            ("array/findIndex", 2) => Site::Scan(Scan::FindIndex),
            ("array/reduce", 3) => Site::Reduce { chunked: false },
            ("array/preduce", 3) => Site::Reduce { chunked: true },
            ("object/get", 2) => Site::ObjectGet,
            ("as", 2) => Site::As,
            _ => return None,
        })
    }
}

/// Where an operator goes for the given argument shapes: lowered here, or called through the kernel.
enum Route {
    Lowered(Native, Shape),
    Called(Shape),
}

/// The one decision inference and emission share; an operator lowered here but refused for these shapes goes to the
/// kernel when it has a form for them, and keeps its own refusal when it has none.
fn route(operator: &str, args: &[Shape]) -> Result<Route, Refused> {
    let lowered = match Native::of(operator, args.len()) {
        Some(native) => native.shape(operator, args).map(|shape| shape.map(|shape| (native, shape))),
        None => Ok(None),
    };
    match lowered {
        Ok(Some((native, shape))) => Ok(Route::Lowered(native, shape)),
        Ok(None) => host_call(operator, args).map(|(_, _, shape)| Route::Called(shape)),
        Err(why) => host_call(operator, args)
            .map(|(_, _, shape)| Route::Called(shape))
            .map_err(|_| why),
    }
}

/// How a value is held when it leaves the island or goes to the kernel: a literal string is held as text.
fn held(shape: &Shape) -> Result<Machine, Refused> {
    match shape {
        Shape::Text(_) => Ok(Machine::Text),
        other => memory(other),
    }
}

/// An operator the emitter does not lower, called through the kernel: its id, the machines of its arguments and the
/// shape of its answer.
fn host_call(operator: &str, args: &[Shape]) -> Result<(u32, Vec<Machine>, Shape), Refused> {
    let held = args
        .iter()
        .map(|arg| held(arg).map_err(|why| format!("{operator}: {why}")))
        .collect::<Result<Vec<_>, _>>()?;
    let (Some(machines), Some(id)) = (call_machines_for(operator, &held), operator_id(operator)) else {
        return Err(format!("no compiled form: {operator}/{}", args.len()));
    };
    Ok((id, machines.args, shape_of(&machines.result)?))
}

/// Where a value is held in a wasm function: its locals, mirroring its shape.
#[derive(Debug, Clone)]
enum Loc {
    Unit,
    F(u32),
    /// A tag (i32, 1 for an int) and the float's bits or the int (i64).
    N(u32, u32),
    B(u32),
    R(Vec<(String, Loc)>),
    L(u32, u32),
    O(u32, Box<Loc>),
}

fn leaves(loc: &Loc, out: &mut Vec<(u32, ValType)>) {
    match loc {
        Loc::Unit => {}
        Loc::F(l) => out.push((*l, ValType::F64)),
        Loc::N(t, b) => {
            out.push((*t, ValType::I32));
            out.push((*b, ValType::I64));
        }
        Loc::B(l) => out.push((*l, ValType::I32)),
        Loc::R(fields) => fields.iter().for_each(|(_, f)| leaves(f, out)),
        Loc::L(p, n) => {
            out.push((*p, ValType::I32));
            out.push((*n, ValType::I32));
        }
        Loc::O(p, inner) => {
            out.push((*p, ValType::I32));
            leaves(inner, out);
        }
    }
}

fn val_types(shape: &Shape) -> Vec<ValType> {
    match shape {
        Shape::Bottom | Shape::Null | Shape::Text(_) => vec![],
        Shape::Float => vec![ValType::F64],
        Shape::Num => vec![ValType::I32, ValType::I64],
        Shape::Bool => vec![ValType::I32],
        Shape::Record(fields) | Shape::View(fields) => {
            fields.iter().flat_map(|(_, s)| val_types(s)).collect()
        }
        Shape::List(_) | Shape::Str => vec![ValType::I32, ValType::I32],
        Shape::Opt(inner) => std::iter::once(ValType::I32)
            .chain(val_types(inner))
            .collect(),
    }
}

const POW: u32 = 0;
const CALL: u32 = 1;
// Helpers and steps count from the first defined function, after the imports (`Types::imports`).
const ALLOC: u32 = 0;
const NUM_F64: u32 = 1;
const NUM_CMP: u32 = 2;
const INT_FLOAT_CMP: u32 = 3;
const WHOLE_INDEX: u32 = 4;
const FLOAT_MAX: u32 = 5;
const FLOAT_MIN: u32 = 6;
const NUM_CLAMP: u32 = 7;
const NUM_NEG: u32 = 8;
const STEPS: u32 = 9;
const HEAP: u32 = 0;
const STEPS_LEFT: u32 = 1;
/// Where the string literals sit once a run has copied its data segment to the heap.
const TEXT: u32 = 2;

fn mem(offset: u32, align: u32) -> MemArg {
    MemArg {
        offset: u64::from(offset),
        align,
        memory_index: 0,
    }
}

struct Types {
    section: TypeSection,
    known: HashMap<(Vec<ValType>, Vec<ValType>), u32>,
    imports: u32,
}

impl Types {
    fn of(&mut self, params: Vec<ValType>, results: Vec<ValType>) -> u32 {
        if let Some(index) = self.known.get(&(params.clone(), results.clone())) {
            return *index;
        }
        let index = self.known.len() as u32;
        self.section.ty().function(params.clone(), results.clone());
        self.known.insert((params, results), index);
        index
    }
}

struct Body {
    params: u32,
    locals: Vec<ValType>,
    code: Vec<Instruction<'static>>,
}

impl Body {
    fn new(params: u32) -> Body {
        Body {
            params,
            locals: Vec::new(),
            code: Vec::new(),
        }
    }

    fn local(&mut self, ty: ValType) -> u32 {
        self.locals.push(ty);
        self.params + self.locals.len() as u32 - 1
    }

    fn i(&mut self, instruction: Instruction<'static>) -> &mut Self {
        self.code.push(instruction);
        self
    }

    fn finish(self) -> Function {
        let mut function = Function::new(self.locals.into_iter().map(|ty| (1, ty)));
        for instruction in &self.code {
            function.instruction(instruction);
        }
        function.instruction(&Instruction::End);
        function
    }

    /// The tag and bits locals of a fresh number.
    fn fresh_num(&mut self) -> (u32, u32) {
        let tag = self.local(ValType::I32);
        (tag, self.local(ValType::I64))
    }

    fn fresh(&mut self, shape: &Shape) -> Loc {
        match shape {
            Shape::Bottom | Shape::Null | Shape::Text(_) => Loc::Unit,
            Shape::Float => Loc::F(self.local(ValType::F64)),
            Shape::Num => {
                let (tag, bits) = self.fresh_num();
                Loc::N(tag, bits)
            }
            Shape::Bool => Loc::B(self.local(ValType::I32)),
            Shape::Record(fields) | Shape::View(fields) => Loc::R(
                fields
                    .iter()
                    .map(|(n, s)| (n.clone(), self.fresh(s)))
                    .collect(),
            ),
            Shape::List(_) | Shape::Str => {
                let ptr = self.local(ValType::I32);
                Loc::L(ptr, self.local(ValType::I32))
            }
            Shape::Opt(inner) => {
                let present = self.local(ValType::I32);
                Loc::O(present, Box::new(self.fresh(inner)))
            }
        }
    }

    fn push(&mut self, loc: &Loc) {
        let mut all = Vec::new();
        leaves(loc, &mut all);
        for (local, _) in all {
            self.i(Instruction::LocalGet(local));
        }
    }

    fn pop_into(&mut self, loc: &Loc) {
        let mut all = Vec::new();
        leaves(loc, &mut all);
        for (local, _) in all.into_iter().rev() {
            self.i(Instruction::LocalSet(local));
        }
    }

    fn assign(&mut self, to: &Loc, from: &Loc) {
        self.push(from);
        self.pop_into(to);
    }

    /// `steps_left -= n`, trapping once it goes below zero.
    fn charge(&mut self, n: u32) {
        if n == 0 {
            return;
        }
        self.i(Instruction::GlobalGet(STEPS_LEFT))
            .i(Instruction::I64Const(i64::from(n)))
            .i(Instruction::I64Sub)
            .i(Instruction::GlobalSet(STEPS_LEFT))
            .i(Instruction::GlobalGet(STEPS_LEFT))
            .i(Instruction::I64Const(0))
            .i(Instruction::I64LtS);
        self.trap_if();
    }

    fn trap_if(&mut self) {
        self.i(Instruction::If(BlockType::Empty))
            .i(Instruction::Unreachable)
            .i(Instruction::End);
    }

    /// `loc` as `to` (its shape `from`), widening a float to a tagged number and a value to an optional one.
    fn coerce(&mut self, loc: &Loc, from: &Shape, to: &Shape) -> Result<Loc, Refused> {
        if from == to {
            return Ok(loc.clone());
        }
        Ok(match (from, to, loc) {
            (Shape::Bottom, _, _) | (Shape::Null, Shape::Opt(_), _) => {
                let fresh = self.fresh(to);
                if let Loc::O(present, _) = &fresh {
                    self.i(Instruction::I32Const(0))
                        .i(Instruction::LocalSet(*present));
                }
                fresh
            }
            (Shape::Float, Shape::Num, Loc::F(f)) => {
                let (tag, bits) = (self.local(ValType::I32), self.local(ValType::I64));
                self.i(Instruction::I32Const(0))
                    .i(Instruction::LocalSet(tag));
                self.i(Instruction::LocalGet(*f))
                    .i(Instruction::I64ReinterpretF64)
                    .i(Instruction::LocalSet(bits));
                Loc::N(tag, bits)
            }
            (Shape::Opt(x), Shape::Opt(y), Loc::O(present, inner)) => {
                Loc::O(*present, Box::new(self.coerce(inner, x, y)?))
            }
            (x, Shape::Opt(y), _) => {
                let present = self.local(ValType::I32);
                self.i(Instruction::I32Const(1))
                    .i(Instruction::LocalSet(present));
                Loc::O(present, Box::new(self.coerce(loc, x, y)?))
            }
            (Shape::Record(xs), Shape::Record(ys), Loc::R(locs)) => Loc::R(
                xs.iter()
                    .zip(ys)
                    .zip(locs)
                    .map(|(((name, x), (_, y)), (_, l))| Ok((name.clone(), self.coerce(l, x, y)?)))
                    .collect::<Result<_, Refused>>()?,
            ),
            (Shape::Record(xs) | Shape::View(xs), Shape::View(ys), Loc::R(locs)) => Loc::R(
                ys.iter()
                    .map(|(name, y)| {
                        let k = xs
                            .iter()
                            .position(|(n, _)| n == name)
                            .ok_or_else(|| format!("no field {name}"))?;
                        Ok((name.clone(), self.coerce(&locs[k].1, &xs[k].1, y)?))
                    })
                    .collect::<Result<_, Refused>>()?,
            ),
            (Shape::List(_), Shape::List(_), Loc::L(..)) => loc.clone(),
            _ => return Err(format!("no conversion from {from:?} to {to:?}")),
        })
    }

    /// The value inside an optional, trapping when it is null (the engine fails there).
    fn required<'l>(&mut self, loc: &'l Loc, shape: &'l Shape) -> (&'l Loc, &'l Shape) {
        match (loc, shape) {
            (Loc::O(present, inner), Shape::Opt(inner_shape)) => {
                self.i(Instruction::LocalGet(*present))
                    .i(Instruction::I32Eqz);
                self.trap_if();
                (inner, inner_shape)
            }
            other => other,
        }
    }

    /// Pushes the number held at `loc` as a float, an int promoted as the engine promotes it.
    fn float(&mut self, loc: &Loc) -> Result<(), Refused> {
        match loc {
            Loc::F(f) => {
                self.i(Instruction::LocalGet(*f));
            }
            Loc::N(t, b) => {
                self.i(Instruction::LocalGet(*b))
                    .i(Instruction::F64ConvertI64S)
                    .i(Instruction::LocalGet(*b))
                    .i(Instruction::F64ReinterpretI64)
                    .i(Instruction::LocalGet(*t))
                    .i(Instruction::Select);
            }
            other => return Err(format!("{other:?} is not a number")),
        }
        Ok(())
    }

    /// Pushes the tag and the bits of the number at `loc`.
    fn tagged(&mut self, loc: &Loc) -> Result<(), Refused> {
        match loc {
            Loc::F(f) => {
                self.i(Instruction::I32Const(0))
                    .i(Instruction::LocalGet(*f))
                    .i(Instruction::I64ReinterpretF64);
            }
            Loc::N(t, b) => {
                self.i(Instruction::LocalGet(*t))
                    .i(Instruction::LocalGet(*b));
            }
            other => return Err(format!("{other:?} is not a number")),
        }
        Ok(())
    }

    fn store(&mut self, base: u32, offset: u32, loc: &Loc, shape: &Shape) -> Result<(), Refused> {
        match (loc, shape) {
            (_, Shape::Null) => {
                self.i(Instruction::LocalGet(base))
                    .i(Instruction::I64Const(0))
                    .i(Instruction::I64Store(mem(offset, 3)));
            }
            (Loc::F(f), _) => {
                self.i(Instruction::LocalGet(base))
                    .i(Instruction::I64Const(0))
                    .i(Instruction::I64Store(mem(offset, 3)));
                self.i(Instruction::LocalGet(base))
                    .i(Instruction::LocalGet(*f))
                    .i(Instruction::F64Store(mem(offset + 8, 3)));
            }
            (Loc::N(t, b), _) => {
                self.i(Instruction::LocalGet(base))
                    .i(Instruction::LocalGet(*t))
                    .i(Instruction::I64ExtendI32U)
                    .i(Instruction::I64Store(mem(offset, 3)));
                self.i(Instruction::LocalGet(base))
                    .i(Instruction::LocalGet(*b))
                    .i(Instruction::I64Store(mem(offset + 8, 3)));
            }
            (Loc::B(l), _) => {
                self.i(Instruction::LocalGet(base))
                    .i(Instruction::LocalGet(*l))
                    .i(Instruction::I64ExtendI32U)
                    .i(Instruction::I64Store(mem(offset, 3)));
            }
            (Loc::R(locs), Shape::Record(fields)) => {
                let mut at = offset;
                for ((_, l), (_, s)) in locs.iter().zip(fields) {
                    self.store(base, at, l, s)?;
                    at += memory(s)?.size();
                }
            }
            (Loc::L(p, n), _) => {
                self.i(Instruction::LocalGet(base))
                    .i(Instruction::LocalGet(*p))
                    .i(Instruction::I32Store(mem(offset, 2)));
                self.i(Instruction::LocalGet(base))
                    .i(Instruction::LocalGet(*n))
                    .i(Instruction::I32Store(mem(offset + 4, 2)));
            }
            (Loc::O(present, inner), Shape::Opt(inner_shape)) => {
                self.i(Instruction::LocalGet(base))
                    .i(Instruction::LocalGet(*present))
                    .i(Instruction::I64ExtendI32U)
                    .i(Instruction::I64Store(mem(offset, 3)));
                self.store(base, offset + 8, inner, inner_shape)?;
            }
            (loc, shape) => return Err(format!("no store of {loc:?} as {shape:?}")),
        }
        Ok(())
    }

    fn load(&mut self, base: u32, offset: u32, shape: &Shape) -> Result<Loc, Refused> {
        let loc = self.fresh(shape);
        match (&loc, shape) {
            (Loc::Unit, _) => {}
            (Loc::F(f), _) => {
                self.i(Instruction::LocalGet(base))
                    .i(Instruction::F64Load(mem(offset + 8, 3)))
                    .i(Instruction::LocalSet(*f));
            }
            (Loc::N(t, b), _) => {
                self.i(Instruction::LocalGet(base))
                    .i(Instruction::I64Load(mem(offset, 3)))
                    .i(Instruction::I32WrapI64)
                    .i(Instruction::LocalSet(*t));
                self.i(Instruction::LocalGet(base))
                    .i(Instruction::I64Load(mem(offset + 8, 3)))
                    .i(Instruction::LocalSet(*b));
            }
            (Loc::B(l), _) => {
                self.i(Instruction::LocalGet(base))
                    .i(Instruction::I64Load(mem(offset, 3)))
                    .i(Instruction::I32WrapI64)
                    .i(Instruction::LocalSet(*l));
            }
            (Loc::R(locs), Shape::Record(fields)) => {
                let mut at = offset;
                for ((_, l), (_, s)) in locs.iter().zip(fields) {
                    let loaded = self.load(base, at, s)?;
                    self.assign(l, &loaded);
                    at += memory(s)?.size();
                }
            }
            (Loc::L(p, n), _) => {
                self.i(Instruction::LocalGet(base))
                    .i(Instruction::I32Load(mem(offset, 2)))
                    .i(Instruction::LocalSet(*p));
                self.i(Instruction::LocalGet(base))
                    .i(Instruction::I32Load(mem(offset + 4, 2)))
                    .i(Instruction::LocalSet(*n));
            }
            (Loc::O(present, inner), Shape::Opt(inner_shape)) => {
                self.i(Instruction::LocalGet(base))
                    .i(Instruction::I64Load(mem(offset, 3)))
                    .i(Instruction::I32WrapI64)
                    .i(Instruction::LocalSet(*present));
                let loaded = self.load(base, offset + 8, inner_shape)?;
                self.assign(inner, &loaded);
            }
            (loc, shape) => return Err(format!("no load of {shape:?} into {loc:?}")),
        }
        Ok(loc)
    }

    /// The address of element `index` (an i32 local) of the list at `ptr`, in a fresh local.
    fn element_at(&mut self, ptr: u32, index: u32, size: u32) -> u32 {
        let at = self.local(ValType::I32);
        self.i(Instruction::LocalGet(ptr))
            .i(Instruction::LocalGet(index))
            .i(Instruction::I32Const(size as i32))
            .i(Instruction::I32Mul)
            .i(Instruction::I32Add)
            .i(Instruction::LocalSet(at));
        at
    }
}

struct Gen<'s, 'm> {
    shapes: &'s Shapes<'m>,
    types: Types,
    calls: Vec<IslandCall>,
    /// Every string literal once, in the data segment, and the offset of each.
    text: Vec<u8>,
    texts: HashMap<String, u32>,
}

impl<'s, 'm> Gen<'s, 'm> {
    fn module(shapes: &Shapes<'_>, result: &Shape) -> Result<(Vec<u8>, Vec<IslandCall>), Refused> {
        let mut gen = Gen {
            calls: Vec::new(),
            text: Vec::new(),
            texts: HashMap::new(),
            shapes,
            types: Types {
                section: TypeSection::new(),
                known: HashMap::new(),
                imports: if shapes.host_calls { 2 } else { 1 },
            },
        };
        let mut imports = ImportSection::new();
        let pow = gen
            .types
            .of(vec![ValType::F64, ValType::F64], vec![ValType::F64]);
        imports.import("kernel", "pow", EntityType::Function(pow));
        if shapes.host_calls {
            let call = gen.types.of(vec![ValType::I32, ValType::I32], vec![ValType::I32]);
            imports.import("kernel", "call", EntityType::Function(call));
        }
        let mut bodies: Vec<(u32, Function)> = helpers(&mut gen.types);
        for f in 0..shapes.module.functions.len() {
            bodies.push(gen.function(f)?);
        }
        bodies.push(gen.run(result)?);
        let mut functions = FunctionSection::new();
        let mut code = CodeSection::new();
        for (ty, body) in &bodies {
            functions.function(*ty);
            code.function(body);
        }
        let mut memories = MemorySection::new();
        memories.memory(MemoryType {
            minimum: 1,
            maximum: None,
            memory64: false,
            shared: false,
            page_size_log2: None,
        });
        let mut globals = GlobalSection::new();
        globals.global(
            GlobalType {
                val_type: ValType::I32,
                mutable: true,
                shared: false,
            },
            &ConstExpr::i32_const(0),
        );
        globals.global(
            GlobalType {
                val_type: ValType::I64,
                mutable: true,
                shared: false,
            },
            &ConstExpr::i64_const(i64::MAX),
        );
        if !gen.text.is_empty() {
            globals.global(
                GlobalType {
                    val_type: ValType::I32,
                    mutable: true,
                    shared: false,
                },
                &ConstExpr::i32_const(0),
            );
        }
        let mut exports = ExportSection::new();
        exports.export("memory", ExportKind::Memory, 0);
        exports.export("heap", ExportKind::Global, HEAP);
        exports.export("steps_left", ExportKind::Global, STEPS_LEFT);
        exports.export("alloc", ExportKind::Func, gen.types.imports + ALLOC);
        exports.export("run", ExportKind::Func, gen.types.imports + bodies.len() as u32 - 1);
        let mut module = Module::new();
        module
            .section(&gen.types.section)
            .section(&imports)
            .section(&functions)
            .section(&memories)
            .section(&globals)
            .section(&exports);
        if !gen.text.is_empty() {
            module.section(&DataCountSection { count: 1 });
        }
        module.section(&code);
        if !gen.text.is_empty() {
            let mut data = DataSection::new();
            data.passive(gen.text.iter().copied());
            module.section(&data);
        }
        Ok((module.finish(), gen.calls))
    }

    fn signature(&mut self, f: usize) -> (Vec<ValType>, Vec<ValType>) {
        let params = self.shapes.params[f].iter().flat_map(val_types).collect();
        let results = val_types(&self.shapes.results[f]);
        (params, results)
    }

    fn function(&mut self, f: usize) -> Result<(u32, Function), Refused> {
        let (params, results) = self.signature(f);
        let ty = self.types.of(params.clone(), results);
        let mut body = Body::new(params.len() as u32);
        let module: &'m StepModule = self.shapes.module;
        let function = &module.functions[f];
        if !self.shapes.inferred[f] {
            body.i(Instruction::Unreachable);
            return Ok((ty, body.finish()));
        }
        let mut next = 0u32;
        let mut values: HashMap<u32, Loc> = HashMap::new();
        for ((_, id), shape) in function.params.iter().zip(&self.shapes.params[f]) {
            let loc = param_loc(shape, &mut next);
            values.insert(id.0, loc);
        }
        let mut code = FnGen {
            gen: self,
            f,
            function,
            body,
            values,
            joins: HashMap::new(),
            narrowed: HashMap::new(),
        };
        code.from(0)?;
        code.body.i(Instruction::Unreachable);
        body = code.body;
        Ok((ty, body.finish()))
    }

    fn run(&mut self, result: &Shape) -> Result<(u32, Function), Refused> {
        let ty = self.types.of(vec![ValType::I32], vec![ValType::I32]);
        let mut body = Body::new(1);
        body.i(Instruction::LocalGet(0))
            .i(Instruction::GlobalSet(HEAP));
        body.i(Instruction::Call(self.types.imports + STEPS));
        let (answer, stored) = match result {
            Shape::Text(text) => (literal(&mut body, self, text), Shape::Str),
            _ => {
                let answer = body.fresh(result);
                body.pop_into(&answer);
                (answer, result.clone())
            }
        };
        let at = body.local(ValType::I32);
        body.i(Instruction::I32Const(memory(&stored)?.size() as i32))
            .i(Instruction::Call(self.types.imports + ALLOC))
            .i(Instruction::LocalSet(at));
        body.store(at, 0, &answer, &stored)?;
        body.i(Instruction::I32Const(ANSWER as i32))
            .i(Instruction::LocalGet(at))
            .i(Instruction::I32Store(mem(0, 2)));
        body.i(Instruction::I32Const(0));
        if !self.text.is_empty() {
            let size = self.text.len() as i32;
            let init = [
                Instruction::I32Const(size),
                Instruction::Call(self.types.imports + ALLOC),
                Instruction::GlobalSet(TEXT),
                Instruction::GlobalGet(TEXT),
                Instruction::I32Const(0),
                Instruction::I32Const(size),
                Instruction::MemoryInit { mem: 0, data_index: 0 },
            ];
            body.code.splice(2..2, init);
        }
        Ok((ty, body.finish()))
    }
}

/// The string literals sit once in a data segment that a run copies to the heap on entry, clear of the inputs the
/// host writes; a use reads its place there.
fn entries(block: &orbital_core_base::ir::step::Block) -> u32 {
    block.steps
}

/// The steps each block charges on entry, function by function, in block order.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn block_charges(module: &StepModule) -> Vec<u32> {
    module.functions.iter().flat_map(|function| function.blocks.iter().map(entries)).collect()
}

fn literal(body: &mut Body, gen: &mut Gen, text: &str) -> Loc {
    let at = match gen.texts.get(text) {
        Some(at) => *at,
        None => {
            let at = gen.text.len() as u32;
            gen.text.extend_from_slice(text.as_bytes());
            gen.texts.insert(text.to_string(), at);
            at
        }
    };
    let (ptr, len) = (body.local(ValType::I32), body.local(ValType::I32));
    if text.is_empty() {
        body.i(Instruction::I32Const(0)).i(Instruction::LocalSet(ptr));
    } else {
        body.i(Instruction::GlobalGet(TEXT))
            .i(Instruction::I32Const(at as i32))
            .i(Instruction::I32Add)
            .i(Instruction::LocalSet(ptr));
    }
    body
        .i(Instruction::I32Const(text.len() as i32))
        .i(Instruction::LocalSet(len));
    Loc::L(ptr, len)
}

fn param_loc(shape: &Shape, next: &mut u32) -> Loc {
    let mut take = || {
        *next += 1;
        *next - 1
    };
    match shape {
        Shape::Bottom | Shape::Null | Shape::Text(_) => Loc::Unit,
        Shape::Float => Loc::F(take()),
        Shape::Num => {
            let tag = take();
            Loc::N(tag, take())
        }
        Shape::Bool => Loc::B(take()),
        Shape::Record(fields) | Shape::View(fields) => Loc::R(
            fields
                .iter()
                .map(|(n, s)| (n.clone(), param_loc(s, next)))
                .collect(),
        ),
        Shape::List(_) | Shape::Str => {
            let ptr = take();
            Loc::L(ptr, take())
        }
        Shape::Opt(inner) => {
            let present = take();
            Loc::O(present, Box::new(param_loc(inner, next)))
        }
    }
}

struct FnGen<'g, 's, 'm> {
    gen: &'g mut Gen<'s, 'm>,
    f: usize,
    function: &'m StepFunction,
    body: Body,
    values: HashMap<u32, Loc>,
    joins: HashMap<usize, Vec<Loc>>,
    narrowed: HashMap<u32, (Shape, Loc)>,
}

impl FnGen<'_, '_, '_> {
    fn shape(&self, id: ValueId) -> Result<Shape, Refused> {
        if let Some((shape, _)) = self.narrowed.get(&id.0) {
            return Ok(shape.clone());
        }
        value(&self.gen.shapes.values[self.f], id)
    }

    fn loc(&self, id: ValueId) -> Result<Loc, Refused> {
        if let Some((_, loc)) = self.narrowed.get(&id.0) {
            return Ok(loc.clone());
        }
        self.values
            .get(&id.0)
            .cloned()
            .ok_or_else(|| format!("%{} is not held", id.0))
    }

    fn from(&mut self, block: usize) -> Result<Option<usize>, Refused> {
        let mut proved = HashMap::new();
        for (id, shape) in &self.gen.shapes.narrows[self.f][block] {
            let Loc::O(_, inner) = self
                .values
                .get(id)
                .cloned()
                .ok_or_else(|| format!("%{id} is not held"))?
            else {
                return Err(format!(
                    "%{id} is proved present but is not held as optional"
                ));
            };
            proved.insert(*id, (shape.clone(), *inner));
        }
        let outer = std::mem::replace(&mut self.narrowed, proved);
        let answer = self.region(block);
        self.narrowed = outer;
        answer
    }

    /// Emits from `block` on; answers the block control continues at after its region, or `None` once it returned.
    fn region(&mut self, block: usize) -> Result<Option<usize>, Refused> {
        let function = self.function;
        let current = &function.blocks[block];
        if let Some(locs) = self.joins.get(&block).cloned() {
            for ((id, _), loc) in current.params.iter().zip(locs) {
                self.values.insert(id.0, loc);
            }
        }
        self.body.charge(entries(current));
        for inst in &current.insts {
            let loc = self.inst(inst.result, &inst.op)?;
            self.values.insert(inst.result.0, loc);
        }
        match &current.terminator {
            Terminator::Return { value: arg } => {
                let (loc, from) = (self.loc(arg.value)?, self.shape(arg.value)?);
                let to = self.gen.shapes.results[self.f].clone();
                let answer = self.body.coerce(&loc, &from, &to)?;
                self.body.push(&answer);
                self.body.i(Instruction::Return);
                Ok(None)
            }
            Terminator::Jump { to, args } => {
                let to = to.0 as usize;
                let targets: Vec<Shape> = function.blocks[to]
                    .params
                    .iter()
                    .map(|(id, _)| self.shape(*id))
                    .collect::<Result<_, _>>()?;
                if !self.joins.contains_key(&to) {
                    let fresh = targets.iter().map(|s| self.body.fresh(s)).collect();
                    self.joins.insert(to, fresh);
                }
                let dests = self.joins[&to].clone();
                for ((arg, target), dest) in args.iter().zip(&targets).zip(&dests) {
                    let (loc, from) = (self.loc(arg.value)?, self.shape(arg.value)?);
                    let moved = self.body.coerce(&loc, &from, target)?;
                    self.body.assign(dest, &moved);
                }
                Ok(Some(to))
            }
            Terminator::Branch {
                condition,
                then,
                otherwise,
            } => {
                let Loc::B(cond) = self.loc(*condition)? else {
                    return Err("a branch on a value that is not a boolean".to_string());
                };
                self.body
                    .i(Instruction::LocalGet(cond))
                    .i(Instruction::If(BlockType::Empty));
                let first = self.from(then.0 as usize)?;
                self.body.i(Instruction::Else);
                let second = self.from(otherwise.0 as usize)?;
                self.body.i(Instruction::End);
                match (first, second) {
                    (Some(a), Some(b)) if a != b => {
                        Err("a branch whose arms meet in two places".to_string())
                    }
                    (Some(join), _) | (None, Some(join)) => self.from(join),
                    (None, None) => Ok(None),
                }
            }
        }
    }

    fn number(&mut self, id: ValueId) -> Result<Loc, Refused> {
        let (loc, shape) = (self.loc(id)?, self.shape(id)?);
        let (inner, _) = self.body.required(&loc, &shape);
        Ok(inner.clone())
    }

    fn record(&mut self, id: ValueId) -> Result<(Loc, Shape), Refused> {
        let (loc, shape) = (self.loc(id)?, self.shape(id)?);
        let (inner, inner_shape) = self.body.required(&loc, &shape);
        Ok((inner.clone(), inner_shape.clone()))
    }

    fn field_float(&mut self, record: &(Loc, Shape), name: &str) -> Result<u32, Refused> {
        let (Loc::R(locs), Shape::Record(shapes) | Shape::View(shapes)) = record else {
            return Err(format!("{name} of a value that is not a record"));
        };
        let at = shapes
            .iter()
            .position(|(n, _)| n == name)
            .ok_or_else(|| format!("no field {name}"))?;
        let (loc, shape) = (&locs[at].1, &shapes[at].1);
        let (inner, _) = self.body.required(loc, shape);
        let inner = inner.clone();
        let out = self.body.local(ValType::F64);
        self.body.float(&inner)?;
        self.body.i(Instruction::LocalSet(out));
        Ok(out)
    }

    /// `0 + n` as the walker folds a sum: an int stays, a float turns -0.0 into 0.0.
    fn zero_plus(&mut self, n: &Loc) -> Loc {
        match n {
            Loc::F(f) => {
                self.body
                    .i(Instruction::LocalGet(*f))
                    .i(Instruction::F64Const(0.0))
                    .i(Instruction::F64Add);
                Loc::F(self.set_float())
            }
            Loc::N(t, b) => {
                let (ot, ob) = self.body.fresh_num();
                self.body
                    .i(Instruction::LocalGet(*b))
                    .i(Instruction::LocalGet(*b))
                    .i(Instruction::F64ReinterpretI64)
                    .i(Instruction::F64Const(0.0))
                    .i(Instruction::F64Add)
                    .i(Instruction::I64ReinterpretF64)
                    .i(Instruction::LocalGet(*t))
                    .i(Instruction::Select)
                    .i(Instruction::LocalSet(ob))
                    .i(Instruction::LocalGet(*t))
                    .i(Instruction::LocalSet(ot));
                Loc::N(ot, ob)
            }
            other => other.clone(),
        }
    }

    fn set_float(&mut self) -> u32 {
        let out = self.body.local(ValType::F64);
        self.body.i(Instruction::LocalSet(out));
        out
    }

    fn inst(&mut self, result: ValueId, op: &Op) -> Result<Loc, Refused> {
        let shape = self.shape(result)?;
        Ok(match op {
            Op::Null | Op::Text { .. } => Loc::Unit,
            Op::Bool { value } => {
                let l = self.body.local(ValType::I32);
                self.body
                    .i(Instruction::I32Const(i32::from(*value)))
                    .i(Instruction::LocalSet(l));
                Loc::B(l)
            }
            Op::Number { value } => {
                let l = self.body.local(ValType::F64);
                self.body
                    .i(Instruction::F64Const(*value))
                    .i(Instruction::LocalSet(l));
                Loc::F(l)
            }
            Op::Read { .. } => {
                let at = self.gen.shapes.reads[&(self.f, result.0)];
                let offset = INPUTS
                    + self.gen.shapes.inputs[..at]
                        .iter()
                        .map(|input| input.machine.size())
                        .sum::<u32>();
                let zero = self.body.local(ValType::I32);
                self.body.load(zero, offset, &shape)?
            }
            Op::Path { base, steps } => {
                let (mut loc, mut at) = (self.loc(*base)?, self.shape(*base)?);
                for step in steps {
                    let PathStep::Key { key } = step else {
                        return Err("a path step".to_string());
                    };
                    let next_shape = match &at {
                        Shape::Null => Shape::Null,
                        Shape::Record(_) | Shape::View(_) => {
                            field(&at, key).cloned().unwrap_or(Shape::Null)
                        }
                        _ => optional(field(&at, key).cloned().unwrap_or(Shape::Null)),
                    };
                    loc = match (&loc, &at) {
                        (Loc::R(locs), Shape::Record(shapes) | Shape::View(shapes)) => {
                            match shapes.iter().position(|(n, _)| n == key) {
                                Some(k) => locs[k].1.clone(),
                                None => Loc::Unit,
                            }
                        }
                        (Loc::O(present, inner), Shape::Opt(inner_shape)) => {
                            let (Loc::R(locs), Shape::Record(shapes) | Shape::View(shapes)) =
                                (&**inner, &**inner_shape)
                            else {
                                return Err(
                                    "a path into an optional that is not a record".to_string()
                                );
                            };
                            match shapes.iter().position(|(n, _)| n == key) {
                                None => Loc::Unit,
                                Some(k) => match (&locs[k].1, &shapes[k].1) {
                                    (Loc::O(field_present, field_inner), Shape::Opt(_)) => {
                                        let both = self.body.local(ValType::I32);
                                        self.body
                                            .i(Instruction::LocalGet(*present))
                                            .i(Instruction::LocalGet(*field_present))
                                            .i(Instruction::I32And)
                                            .i(Instruction::LocalSet(both));
                                        Loc::O(both, field_inner.clone())
                                    }
                                    (Loc::Unit, _) => Loc::Unit,
                                    (field_loc, _) => Loc::O(*present, Box::new(field_loc.clone())),
                                },
                            }
                        }
                        (Loc::Unit, Shape::Null) => Loc::Unit,
                        _ => return Err("a path into a value that is not a record".to_string()),
                    };
                    at = next_shape;
                }
                loc
            }
            Op::Box { value } => self.loc(*value)?,
            Op::Truth { value } => {
                let (loc, from) = (self.loc(*value)?, self.shape(*value)?);
                let (inner, inner_shape) = self.body.required(&loc, &from);
                match (inner, inner_shape) {
                    (Loc::B(l), Shape::Bool) => Loc::B(*l),
                    _ => {
                        self.body.i(Instruction::Unreachable);
                        let l = self.body.local(ValType::I32);
                        Loc::B(l)
                    }
                }
            }
            Op::IsNull { value } => {
                let l = self.body.local(ValType::I32);
                match (self.loc(*value)?, self.shape(*value)?) {
                    (_, Shape::Null) => {
                        self.body.i(Instruction::I32Const(1));
                    }
                    (Loc::O(present, _), _) => {
                        self.body
                            .i(Instruction::LocalGet(present))
                            .i(Instruction::I32Eqz);
                    }
                    _ => {
                        self.body.i(Instruction::I32Const(0));
                    }
                }
                self.body.i(Instruction::LocalSet(l));
                Loc::B(l)
            }
            Op::Call { operator, args } => self.call(operator, args, &shape)?,
            Op::SiteCall { operator, operands } => self.site(operator, operands, &shape)?,
            Op::List { items } => {
                let Shape::List(of) = &shape else {
                    return Err("a list literal".to_string());
                };
                let size = memory(of)?.size();
                let ptr = self.body.local(ValType::I32);
                let len = self.body.local(ValType::I32);
                self.body
                    .i(Instruction::I32Const((size * items.len() as u32) as i32))
                    .i(Instruction::Call(self.gen.types.imports + ALLOC))
                    .i(Instruction::LocalSet(ptr))
                    .i(Instruction::I32Const(items.len() as i32))
                    .i(Instruction::LocalSet(len));
                for (k, item) in items.iter().enumerate() {
                    let (loc, from) = (self.loc(item.value)?, self.shape(item.value)?);
                    let moved = self.body.coerce(&loc, &from, of)?;
                    self.body.store(ptr, size * k as u32, &moved, of)?;
                }
                Loc::L(ptr, len)
            }
            Op::Record { fields } => Loc::R(by_name(
                fields
                    .iter()
                    .map(|(name, arg)| Ok((name.clone(), self.loc(arg.value)?)))
                    .collect::<Result<_, Refused>>()?,
            )),
            Op::Effect { .. } | Op::HostEffect { .. } | Op::Closure { .. } => {
                return Err("an effect or a function value".to_string())
            }
        })
    }

    fn call(&mut self, operator: &str, args: &[Arg], shape: &Shape) -> Result<Loc, Refused> {
        let shapes = args
            .iter()
            .map(|arg| self.shape(arg.value))
            .collect::<Result<Vec<_>, _>>()?;
        let native = match route(operator, &shapes)? {
            Route::Lowered(native, _) => native,
            Route::Called(..) => return self.host_call(operator, args, shape),
        };
        match native {
            Native::Arith(arith) => {
                let numbers = args
                    .iter()
                    .map(|arg| self.number(arg.value))
                    .collect::<Result<Vec<_>, _>>()?;
                let (int_op, float_op) = match arith {
                    Arith::Add => (Instruction::I64Add, Instruction::F64Add),
                    Arith::Mul => (Instruction::I64Mul, Instruction::F64Mul),
                    Arith::Sub => (Instruction::I64Sub, Instruction::F64Sub),
                };
                if arith == Arith::Sub && numbers.len() == 1 {
                    return Ok(match &numbers[0] {
                        Loc::F(f) => {
                            self.body
                                .i(Instruction::LocalGet(*f))
                                .i(Instruction::F64Neg);
                            Loc::F(self.set_float())
                        }
                        n => {
                            self.body.tagged(n)?;
                            self.body.i(Instruction::Call(self.gen.types.imports + NUM_NEG));
                            let out = self.body.fresh(&Shape::Num);
                            self.body.pop_into(&out);
                            out
                        }
                    });
                }
                let (mut acc, rest) = if arith == Arith::Sub {
                    (numbers[0].clone(), &numbers[1..])
                } else if numbers.is_empty() {
                    let (tag, bits) =
                        (self.body.local(ValType::I32), self.body.local(ValType::I64));
                    let start = i64::from(arith == Arith::Mul);
                    self.body
                        .i(Instruction::I32Const(1))
                        .i(Instruction::LocalSet(tag));
                    self.body
                        .i(Instruction::I64Const(start))
                        .i(Instruction::LocalSet(bits));
                    (Loc::N(tag, bits), &numbers[..])
                } else if arith == Arith::Add {
                    (self.zero_plus(&numbers[0]), &numbers[1..])
                } else {
                    (numbers[0].clone(), &numbers[1..])
                };
                for operand in rest {
                    acc = match (&acc, operand) {
                        (Loc::N(ta, a), Loc::N(tb, b)) => {
                            let (ot, ob) = self.body.fresh_num();
                            tagged_arith(
                                &mut self.body,
                                &int_op,
                                &float_op,
                                (*ta, *a),
                                (*tb, *b),
                                (ot, ob),
                            );
                            Loc::N(ot, ob)
                        }
                        _ => {
                            self.body.float(&acc)?;
                            self.body.float(operand)?;
                            self.body.i(float_op.clone());
                            Loc::F(self.set_float())
                        }
                    };
                }
                self.body.coerce(
                    &acc,
                    &if matches!(acc, Loc::F(_)) {
                        Shape::Float
                    } else {
                        Shape::Num
                    },
                    shape,
                )
            }
            Native::Div => {
                let (a, b) = (self.number(args[0].value)?, self.number(args[1].value)?);
                self.body.float(&a)?;
                let numerator = self.set_float();
                self.body.float(&b)?;
                let denominator = self.set_float();
                let present = self.body.local(ValType::I32);
                self.body
                    .i(Instruction::LocalGet(denominator))
                    .i(Instruction::F64Const(0.0))
                    .i(Instruction::F64Ne)
                    .i(Instruction::LocalSet(present));
                self.body
                    .i(Instruction::LocalGet(numerator))
                    .i(Instruction::LocalGet(denominator))
                    .i(Instruction::F64Div);
                Ok(Loc::O(present, Box::new(Loc::F(self.set_float()))))
            }
            Native::Compare(compare) => {
                let (a, b) = (self.number(args[0].value)?, self.number(args[1].value)?);
                let out = self.body.local(ValType::I32);
                match (&a, &b) {
                    (Loc::F(x), Loc::F(y)) => {
                        self.body
                            .i(Instruction::LocalGet(*x))
                            .i(Instruction::LocalGet(*x))
                            .i(Instruction::F64Ne)
                            .i(Instruction::LocalGet(*y))
                            .i(Instruction::LocalGet(*y))
                            .i(Instruction::F64Ne)
                            .i(Instruction::I32Or);
                        self.body.trap_if();
                        self.body
                            .i(Instruction::LocalGet(*x))
                            .i(Instruction::LocalGet(*y))
                            .i(match compare {
                                Compare::Ge => Instruction::F64Ge,
                                Compare::Gt => Instruction::F64Gt,
                                Compare::Le => Instruction::F64Le,
                                Compare::Lt => Instruction::F64Lt,
                            });
                    }
                    _ => {
                        self.body.tagged(&a)?;
                        self.body.tagged(&b)?;
                        self.body
                            .i(Instruction::Call(self.gen.types.imports + NUM_CMP))
                            .i(Instruction::I32Const(0))
                            .i(match compare {
                                Compare::Ge => Instruction::I32GeS,
                                Compare::Gt => Instruction::I32GtS,
                                Compare::Le => Instruction::I32LeS,
                                Compare::Lt => Instruction::I32LtS,
                            });
                    }
                }
                self.body.i(Instruction::LocalSet(out));
                Ok(Loc::B(out))
            }
            Native::Extreme(extreme) => {
                let present = self.body.local(ValType::I32);
                let best = self.body.local(ValType::F64);
                self.body
                    .i(Instruction::I32Const(0))
                    .i(Instruction::LocalSet(present));
                for arg in args {
                    let Loc::F(x) = self.number(arg.value)? else {
                        return Err("math/max of a tagged number".to_string());
                    };
                    self.body
                        .i(Instruction::LocalGet(x))
                        .i(Instruction::LocalGet(x))
                        .i(Instruction::F64Eq);
                    self.body.i(Instruction::If(BlockType::Empty));
                    self.body
                        .i(Instruction::LocalGet(present))
                        .i(Instruction::I32Eqz)
                        .i(Instruction::LocalGet(x))
                        .i(Instruction::LocalGet(best))
                        .i(match extreme {
                            Extreme::Max => Instruction::F64Gt,
                            Extreme::Min => Instruction::F64Lt,
                        })
                        .i(Instruction::I32Or);
                    self.body
                        .i(Instruction::If(BlockType::Empty))
                        .i(Instruction::LocalGet(x))
                        .i(Instruction::LocalSet(best))
                        .i(Instruction::I32Const(1))
                        .i(Instruction::LocalSet(present))
                        .i(Instruction::End);
                    self.body.i(Instruction::End);
                }
                let finite = self.body.local(ValType::I32);
                self.body
                    .i(Instruction::LocalGet(present))
                    .i(Instruction::LocalGet(best))
                    .i(Instruction::F64Abs)
                    .i(Instruction::F64Const(f64::INFINITY))
                    .i(Instruction::F64Ne)
                    .i(Instruction::I32And)
                    .i(Instruction::LocalSet(finite));
                Ok(Loc::O(finite, Box::new(Loc::F(best))))
            }
            Native::Sqrt | Native::Pow => {
                for arg in args {
                    let n = self.number(arg.value)?;
                    self.body.float(&n)?;
                }
                self.body.i(if matches!(native, Native::Sqrt) {
                    Instruction::F64Sqrt
                } else {
                    Instruction::Call(POW)
                });
                let out = self.set_float();
                let present = self.body.local(ValType::I32);
                self.body
                    .i(Instruction::LocalGet(out))
                    .i(Instruction::LocalGet(out))
                    .i(Instruction::F64Eq)
                    .i(Instruction::LocalSet(present));
                Ok(Loc::O(present, Box::new(Loc::F(out))))
            }
            Native::Clamp => {
                let ns = args
                    .iter()
                    .map(|arg| self.number(arg.value))
                    .collect::<Result<Vec<_>, _>>()?;
                if ns.iter().any(|n| matches!(n, Loc::F(_))) {
                    self.body.float(&ns[0])?;
                    self.body.float(&ns[1])?;
                    self.body.i(Instruction::Call(self.gen.types.imports + FLOAT_MAX));
                    self.body.float(&ns[2])?;
                    self.body.i(Instruction::Call(self.gen.types.imports + FLOAT_MIN));
                    let out = self.set_float();
                    self.body.coerce(&Loc::F(out), &Shape::Float, shape)
                } else {
                    for n in &ns {
                        self.body.tagged(n)?;
                    }
                    self.body.i(Instruction::Call(self.gen.types.imports + NUM_CLAMP));
                    let out = self.body.fresh(&Shape::Num);
                    self.body.pop_into(&out);
                    Ok(out)
                }
            }
            Native::Vector(vector) => {
                let a = self.record(args[0].value)?;
                let (ax, ay) = (self.field_float(&a, "x")?, self.field_float(&a, "y")?);
                let (bx, by) = if matches!(vector, VectorOp::Scale) {
                    let k = self.number(args[1].value)?;
                    self.body.float(&k)?;
                    let k = self.set_float();
                    (k, k)
                } else {
                    let b = self.record(args[1].value)?;
                    (self.field_float(&b, "x")?, self.field_float(&b, "y")?)
                };
                let op = match vector {
                    VectorOp::Add => Instruction::F64Add,
                    VectorOp::Sub => Instruction::F64Sub,
                    VectorOp::Scale => Instruction::F64Mul,
                };
                self.body
                    .i(Instruction::LocalGet(ax))
                    .i(Instruction::LocalGet(bx))
                    .i(op.clone());
                let x = self.set_float();
                self.body
                    .i(Instruction::LocalGet(ay))
                    .i(Instruction::LocalGet(by))
                    .i(op);
                let y = self.set_float();
                Ok(Loc::R(vec![
                    ("x".to_string(), Loc::F(x)),
                    ("y".to_string(), Loc::F(y)),
                ]))
            }
            Native::Length { root } => {
                let a = self.record(args[0].value)?;
                let (x, y) = (self.field_float(&a, "x")?, self.field_float(&a, "y")?);
                self.body
                    .i(Instruction::LocalGet(x))
                    .i(Instruction::LocalGet(x))
                    .i(Instruction::F64Mul)
                    .i(Instruction::LocalGet(y))
                    .i(Instruction::LocalGet(y))
                    .i(Instruction::F64Mul)
                    .i(Instruction::F64Add)
                    .i(Instruction::F64Const(0.0))
                    .i(Instruction::F64Const(0.0))
                    .i(Instruction::F64Mul)
                    .i(Instruction::F64Add);
                if root {
                    self.body.i(Instruction::F64Sqrt);
                }
                Ok(Loc::F(self.set_float()))
            }
            Native::CircleOverlap => {
                let a = self.record(args[0].value)?;
                let (ax, ay, ar) = (
                    self.field_float(&a, "x")?,
                    self.field_float(&a, "y")?,
                    self.field_float(&a, "r")?,
                );
                let b = self.record(args[1].value)?;
                let (bx, by, br) = (
                    self.field_float(&b, "x")?,
                    self.field_float(&b, "y")?,
                    self.field_float(&b, "r")?,
                );
                self.body
                    .i(Instruction::LocalGet(ax))
                    .i(Instruction::LocalGet(bx))
                    .i(Instruction::F64Sub);
                let dx = self.set_float();
                self.body
                    .i(Instruction::LocalGet(ay))
                    .i(Instruction::LocalGet(by))
                    .i(Instruction::F64Sub);
                let dy = self.set_float();
                let out = self.body.local(ValType::I32);
                self.body
                    .i(Instruction::LocalGet(dx))
                    .i(Instruction::LocalGet(dx))
                    .i(Instruction::F64Mul)
                    .i(Instruction::LocalGet(dy))
                    .i(Instruction::LocalGet(dy))
                    .i(Instruction::F64Mul)
                    .i(Instruction::F64Add)
                    .i(Instruction::F64Sqrt)
                    .i(Instruction::LocalGet(ar))
                    .i(Instruction::LocalGet(br))
                    .i(Instruction::F64Add)
                    .i(Instruction::F64Le)
                    .i(Instruction::LocalSet(out));
                Ok(Loc::B(out))
            }
            Native::PointInRect => {
                let p = self.record(args[0].value)?;
                let (px, py) = (self.field_float(&p, "x")?, self.field_float(&p, "y")?);
                let r = self.record(args[1].value)?;
                let (rx, ry) = (self.field_float(&r, "x")?, self.field_float(&r, "y")?);
                let (rw, rh) = (self.field_float(&r, "w")?, self.field_float(&r, "h")?);
                let out = self.body.local(ValType::I32);
                self.body
                    .i(Instruction::LocalGet(px))
                    .i(Instruction::LocalGet(rx))
                    .i(Instruction::F64Ge)
                    .i(Instruction::LocalGet(px))
                    .i(Instruction::LocalGet(rx))
                    .i(Instruction::LocalGet(rw))
                    .i(Instruction::F64Add)
                    .i(Instruction::F64Le)
                    .i(Instruction::I32And)
                    .i(Instruction::LocalGet(py))
                    .i(Instruction::LocalGet(ry))
                    .i(Instruction::F64Ge)
                    .i(Instruction::I32And)
                    .i(Instruction::LocalGet(py))
                    .i(Instruction::LocalGet(ry))
                    .i(Instruction::LocalGet(rh))
                    .i(Instruction::F64Add)
                    .i(Instruction::F64Le)
                    .i(Instruction::I32And)
                    .i(Instruction::LocalSet(out));
                Ok(Loc::B(out))
            }
            Native::Nth => {
                let (list, list_shape) = self.record(args[0].value)?;
                let (Loc::L(ptr, len), Shape::List(of)) = (&list, &list_shape) else {
                    return Err("nth of a value that is not a list".to_string());
                };
                let index = self.number(args[1].value)?;
                if let Loc::N(tag, bits) = &index {
                    self.body
                        .i(Instruction::LocalGet(*tag))
                        .i(Instruction::If(BlockType::Result(ValType::I32)))
                        .i(Instruction::LocalGet(*bits))
                        .i(Instruction::I64Const(4_294_967_295))
                        .i(Instruction::I64GtU);
                    self.body.trap_if();
                    self.body
                        .i(Instruction::LocalGet(*bits))
                        .i(Instruction::I32WrapI64)
                        .i(Instruction::Else)
                        .i(Instruction::LocalGet(*tag))
                        .i(Instruction::LocalGet(*bits))
                        .i(Instruction::Call(self.gen.types.imports + WHOLE_INDEX))
                        .i(Instruction::End);
                } else {
                    self.body.tagged(&index)?;
                    self.body.i(Instruction::Call(self.gen.types.imports + WHOLE_INDEX));
                }
                let at = self.body.local(ValType::I32);
                self.body.i(Instruction::LocalSet(at));
                let present = self.body.local(ValType::I32);
                self.body
                    .i(Instruction::LocalGet(at))
                    .i(Instruction::LocalGet(*len))
                    .i(Instruction::I32LtU)
                    .i(Instruction::LocalSet(present));
                let element = self.body.fresh(of);
                self.body
                    .i(Instruction::LocalGet(present))
                    .i(Instruction::If(BlockType::Empty));
                let size = memory(of)?.size();
                let address = self.body.element_at(*ptr, at, size);
                let loaded = self.body.load(address, 0, of)?;
                self.body.assign(&element, &loaded);
                self.body.i(Instruction::End);
                match element {
                    Loc::O(inner_present, inner) => {
                        let both = self.body.local(ValType::I32);
                        self.body
                            .i(Instruction::LocalGet(present))
                            .i(Instruction::LocalGet(inner_present))
                            .i(Instruction::I32And)
                            .i(Instruction::LocalSet(both));
                        Ok(Loc::O(both, inner))
                    }
                    element => Ok(Loc::O(present, Box::new(element))),
                }
            }
            Native::Fold(fold) => self.list_fold(operator, fold, args[0].value),
            Native::Range => {
                let (start, end) = (self.number(args[0].value)?, self.number(args[1].value)?);
                self.body.float(&start)?;
                let current = self.set_float();
                self.body.float(&end)?;
                let end = self.set_float();
                let (ptr, len, slot, first) = (
                    self.body.local(ValType::I32),
                    self.body.local(ValType::I32),
                    self.body.local(ValType::I32),
                    self.body.local(ValType::F64),
                );
                self.body
                    .i(Instruction::LocalGet(current))
                    .i(Instruction::LocalSet(first))
                    .i(Instruction::I32Const(0))
                    .i(Instruction::LocalSet(len))
                    .i(Instruction::Block(BlockType::Empty))
                    .i(Instruction::Loop(BlockType::Empty))
                    .i(Instruction::LocalGet(current))
                    .i(Instruction::LocalGet(end))
                    .i(Instruction::F64Lt)
                    .i(Instruction::I32Eqz)
                    .i(Instruction::BrIf(1));
                self.body.charge(1);
                self.body
                    .i(Instruction::LocalGet(len))
                    .i(Instruction::I32Const(1))
                    .i(Instruction::I32Add)
                    .i(Instruction::LocalSet(len))
                    .i(Instruction::LocalGet(current))
                    .i(Instruction::F64Const(1.0))
                    .i(Instruction::F64Add)
                    .i(Instruction::LocalSet(current))
                    .i(Instruction::Br(0))
                    .i(Instruction::End)
                    .i(Instruction::End);
                self.body
                    .i(Instruction::LocalGet(len))
                    .i(Instruction::I32Const(16))
                    .i(Instruction::I32Mul)
                    .i(Instruction::Call(self.gen.types.imports + ALLOC))
                    .i(Instruction::LocalSet(ptr))
                    .i(Instruction::LocalGet(first))
                    .i(Instruction::LocalSet(current))
                    .i(Instruction::I32Const(0))
                    .i(Instruction::LocalSet(slot))
                    .i(Instruction::Block(BlockType::Empty))
                    .i(Instruction::Loop(BlockType::Empty))
                    .i(Instruction::LocalGet(slot))
                    .i(Instruction::LocalGet(len))
                    .i(Instruction::I32GeU)
                    .i(Instruction::BrIf(1));
                let at = self.body.element_at(ptr, slot, 16);
                self.body.store(at, 0, &Loc::F(current), &Shape::Float)?;
                self.body
                    .i(Instruction::LocalGet(slot))
                    .i(Instruction::I32Const(1))
                    .i(Instruction::I32Add)
                    .i(Instruction::LocalSet(slot))
                    .i(Instruction::LocalGet(current))
                    .i(Instruction::F64Const(1.0))
                    .i(Instruction::F64Add)
                    .i(Instruction::LocalSet(current))
                    .i(Instruction::Br(0))
                    .i(Instruction::End)
                    .i(Instruction::End);
                Ok(Loc::L(ptr, len))
            }
        }
    }

    /// Runs `each` on the element at every index from `from` to the end of the list.
    fn each_element(
        &mut self,
        (ptr, len): (u32, u32),
        of: &Shape,
        from: i32,
        mut each: impl FnMut(&mut Self, &Loc) -> Result<(), Refused>,
    ) -> Result<(), Refused> {
        let index = self.body.local(ValType::I32);
        self.body
            .i(Instruction::I32Const(from))
            .i(Instruction::LocalSet(index))
            .i(Instruction::Block(BlockType::Empty))
            .i(Instruction::Loop(BlockType::Empty))
            .i(Instruction::LocalGet(index))
            .i(Instruction::LocalGet(len))
            .i(Instruction::I32GeU)
            .i(Instruction::BrIf(1));
        let size = memory(of)?.size();
        let address = self.body.element_at(ptr, index, size);
        let item = self.body.load(address, 0, of)?;
        each(self, &item)?;
        self.body
            .i(Instruction::LocalGet(index))
            .i(Instruction::I32Const(1))
            .i(Instruction::I32Add)
            .i(Instruction::LocalSet(index))
            .i(Instruction::Br(0))
            .i(Instruction::End)
            .i(Instruction::End);
        Ok(())
    }

    /// The first element of a non-empty list.
    fn first_element(&mut self, (ptr, _): (u32, u32), of: &Shape) -> Result<Loc, Refused> {
        let zero = self.body.local(ValType::I32);
        self.body.i(Instruction::I32Const(0)).i(Instruction::LocalSet(zero));
        let size = memory(of)?.size();
        let address = self.body.element_at(ptr, zero, size);
        self.body.load(address, 0, of)
    }

    /// `array/sum`, `array/min`, `array/max` and `array/avg` of a list of numbers, as the walker answers them: an
    /// all-int list folds in ints (the sum traps on overflow), any other list folds as floats from the first element
    /// (the sum from -0.0, as `Iterator::sum`), an empty list sums to the int 0 and has no min, max or average.
    fn list_fold(&mut self, operator: &str, fold: Fold, list: ValueId) -> Result<Loc, Refused> {
        let imports = self.gen.types.imports;
        let (loc, shape) = self.record(list)?;
        let (Loc::L(ptr, len), Shape::List(of)) = (&loc, &shape) else {
            return Err(format!("{operator} of a value that is not a list"));
        };
        let (list, of) = ((*ptr, *len), (**of).clone());
        let floats = match of {
            Shape::Float => true,
            Shape::Num => false,
            ref other => return Err(format!("{operator} of a list of {other:?}")),
        };
        let int_bits = |item: &Loc| match item {
            Loc::N(_, bits) => Ok(*bits),
            _ => Err("a list element that is not a tagged number".to_string()),
        };
        let (tag, bits) = (self.body.local(ValType::I32), self.body.local(ValType::I64));
        let present = self.body.local(ValType::I32);
        self.body
            .i(Instruction::LocalGet(list.1))
            .i(Instruction::I32Const(0))
            .i(Instruction::I32Ne)
            .i(Instruction::LocalSet(present));
        let folded = self.body.local(ValType::F64);
        if fold == Fold::Avg {
            self.body.i(Instruction::F64Const(-0.0)).i(Instruction::LocalSet(folded));
            self.each_element(list, &of, 0, |this, item| {
                this.body.i(Instruction::LocalGet(folded));
                this.body.float(item)?;
                this.body.i(Instruction::F64Add).i(Instruction::LocalSet(folded));
                Ok(())
            })?;
            self.body
                .i(Instruction::I32Const(0))
                .i(Instruction::LocalSet(tag))
                .i(Instruction::LocalGet(folded))
                .i(Instruction::LocalGet(list.1))
                .i(Instruction::F64ConvertI32U)
                .i(Instruction::F64Div)
                .i(Instruction::I64ReinterpretF64)
                .i(Instruction::LocalSet(bits));
            return Ok(Loc::O(present, Box::new(Loc::N(tag, bits))));
        }
        let sum = fold == Fold::Sum;
        let helper = if fold == Fold::Max { FLOAT_MAX } else { FLOAT_MIN };
        if !sum {
            self.body.i(Instruction::LocalGet(present)).i(Instruction::If(BlockType::Empty));
        }
        let all_int = self.body.local(ValType::I32);
        if floats {
            self.body
                .i(Instruction::LocalGet(list.1))
                .i(Instruction::I32Eqz)
                .i(Instruction::LocalSet(all_int));
        } else {
            self.body.i(Instruction::I32Const(1)).i(Instruction::LocalSet(all_int));
            self.each_element(list, &of, 0, |this, item| {
                let Loc::N(item_tag, _) = item else {
                    return Err("a list element that is not a tagged number".to_string());
                };
                this.body
                    .i(Instruction::LocalGet(all_int))
                    .i(Instruction::LocalGet(*item_tag))
                    .i(Instruction::I32And)
                    .i(Instruction::LocalSet(all_int));
                Ok(())
            })?;
        }
        self.body.i(Instruction::LocalGet(all_int)).i(Instruction::If(BlockType::Empty));
        let acc = self.body.local(ValType::I64);
        if sum {
            self.body.i(Instruction::I64Const(0)).i(Instruction::LocalSet(acc));
            if !floats {
                let next = self.body.local(ValType::I64);
                self.each_element(list, &of, 0, |this, item| {
                    let item_bits = int_bits(item)?;
                    this.body
                        .i(Instruction::LocalGet(acc))
                        .i(Instruction::LocalGet(item_bits))
                        .i(Instruction::I64Add)
                        .i(Instruction::LocalSet(next))
                        .i(Instruction::LocalGet(acc))
                        .i(Instruction::LocalGet(next))
                        .i(Instruction::I64Xor)
                        .i(Instruction::LocalGet(item_bits))
                        .i(Instruction::LocalGet(next))
                        .i(Instruction::I64Xor)
                        .i(Instruction::I64And)
                        .i(Instruction::I64Const(0))
                        .i(Instruction::I64LtS);
                    this.body.trap_if();
                    this.body.i(Instruction::LocalGet(next)).i(Instruction::LocalSet(acc));
                    Ok(())
                })?;
            }
        } else if !floats {
            let first = self.first_element(list, &of)?;
            self.body.i(Instruction::LocalGet(int_bits(&first)?)).i(Instruction::LocalSet(acc));
            let wanted = if fold == Fold::Max { Instruction::I64GtS } else { Instruction::I64LtS };
            self.each_element(list, &of, 1, |this, item| {
                let item_bits = int_bits(item)?;
                this.body
                    .i(Instruction::LocalGet(acc))
                    .i(Instruction::LocalGet(item_bits))
                    .i(Instruction::LocalGet(acc))
                    .i(Instruction::LocalGet(item_bits))
                    .i(wanted.clone())
                    .i(Instruction::Select)
                    .i(Instruction::LocalSet(acc));
                Ok(())
            })?;
        }
        self.body
            .i(Instruction::I32Const(1))
            .i(Instruction::LocalSet(tag))
            .i(Instruction::LocalGet(acc))
            .i(Instruction::LocalSet(bits))
            .i(Instruction::Else);
        if sum {
            self.body.i(Instruction::F64Const(-0.0)).i(Instruction::LocalSet(folded));
            self.each_element(list, &of, 0, |this, item| {
                this.body.i(Instruction::LocalGet(folded));
                this.body.float(item)?;
                this.body.i(Instruction::F64Add).i(Instruction::LocalSet(folded));
                Ok(())
            })?;
        } else {
            let first = self.first_element(list, &of)?;
            self.body.float(&first)?;
            self.body.i(Instruction::LocalSet(folded));
            self.each_element(list, &of, 1, |this, item| {
                this.body.i(Instruction::LocalGet(folded));
                this.body.float(item)?;
                this.body.i(Instruction::Call(imports + helper)).i(Instruction::LocalSet(folded));
                Ok(())
            })?;
        }
        self.body
            .i(Instruction::I32Const(0))
            .i(Instruction::LocalSet(tag))
            .i(Instruction::LocalGet(folded))
            .i(Instruction::I64ReinterpretF64)
            .i(Instruction::LocalSet(bits))
            .i(Instruction::End);
        if sum {
            return Ok(Loc::N(tag, bits));
        }
        self.body.i(Instruction::End);
        Ok(Loc::O(present, Box::new(Loc::N(tag, bits))))
    }

    fn host_call(&mut self, operator: &str, args: &[Arg], shape: &Shape) -> Result<Loc, Refused> {
        let shapes = args
            .iter()
            .map(|arg| self.shape(arg.value))
            .collect::<Result<Vec<_>, _>>()?;
        let (op_id, machines, result) = host_call(operator, &shapes)?;
        let call = IslandCall { op_id, args: machines.clone(), result: memory(&result)? };
        let index = match self.gen.calls.iter().position(|known| *known == call) {
            Some(index) => index,
            None => {
                self.gen.calls.push(call);
                self.gen.calls.len() - 1
            }
        };
        let size: u32 = machines.iter().map(Machine::size).sum();
        let base = self.body.local(ValType::I32);
        self.body
            .i(Instruction::I32Const(size as i32))
            .i(Instruction::Call(self.gen.types.imports + ALLOC))
            .i(Instruction::LocalSet(base));
        let mut at = 0;
        for ((arg, arg_shape), machine) in args.iter().zip(&shapes).zip(&machines) {
            match arg_shape {
                Shape::Text(text) => {
                    let loc = literal(&mut self.body, self.gen, text);
                    self.body.store(base, at, &loc, &Shape::Str)?;
                }
                _ => {
                    let loc = self.loc(arg.value)?;
                    self.body.store(base, at, &loc, arg_shape)?;
                }
            }
            at += machine.size();
        }
        let answer = self.body.local(ValType::I32);
        self.body
            .i(Instruction::I32Const(index as i32))
            .i(Instruction::LocalGet(base))
            .i(Instruction::Call(CALL))
            .i(Instruction::LocalTee(answer))
            .i(Instruction::I32Eqz);
        self.body.trap_if();
        self.body.load(answer, 0, shape)
    }

    /// Calls step function `callee` on `args` (each with its shape), then the captures; answers its result.
    fn invoke(
        &mut self,
        callee: usize,
        args: Vec<(Loc, Shape)>,
        captures: &[Arg],
    ) -> Result<Loc, Refused> {
        let params = self.gen.shapes.params[callee].clone();
        let reclaim = !holds_list(&self.gen.shapes.results[callee]);
        let mark = self.body.local(ValType::I32);
        if reclaim {
            self.body
                .i(Instruction::GlobalGet(HEAP))
                .i(Instruction::LocalSet(mark));
        }
        let mut all = args;
        for capture in captures {
            all.push((self.loc(capture.value)?, self.shape(capture.value)?));
        }
        for ((loc, from), to) in all.iter().zip(&params) {
            let moved = self.body.coerce(loc, from, to)?;
            self.body.push(&moved);
        }
        self.body.i(Instruction::Call(self.gen.types.imports + STEPS + callee as u32));
        let answer = self.body.fresh(&self.gen.shapes.results[callee].clone());
        self.body.pop_into(&answer);
        if reclaim {
            self.body
                .i(Instruction::LocalGet(mark))
                .i(Instruction::GlobalSet(HEAP));
        }
        Ok(answer)
    }

    fn site(
        &mut self,
        operator: &str,
        operands: &[SiteOperand],
        shape: &Shape,
    ) -> Result<Loc, Refused> {
        let value = |k: usize| match &operands[k] {
            SiteOperand::Value { arg, .. } => Ok(arg.value),
            SiteOperand::Callable { .. } => Err(format!("{operator}: operand {k} is a function")),
        };
        let callable = |k: usize| match &operands[k] {
            SiteOperand::Callable { function, captures } => {
                Ok((*function as usize, captures.clone()))
            }
            SiteOperand::Value { .. } => Err(format!("{operator}: operand {k} is not a function")),
        };
        let Some(site) = Site::of(operator, operands.len()) else {
            return Err(format!("no compiled form: {operator}"));
        };
        match site {
            Site::Map => {
                let (list, list_shape) = self.record(value(0)?)?;
                let (Loc::L(ptr, len), Shape::List(of)) = (&list, &list_shape) else {
                    return Err("map of a value that is not a list".to_string());
                };
                let (callee, captures) = callable(1)?;
                let Shape::List(out_of) = shape else {
                    return Err("map answers a list".to_string());
                };
                let (in_size, out_size) = (memory(of)?.size(), memory(out_of)?.size());
                let own = self.gen.shapes.module.functions[callee].params.len() - captures.len();
                let (out, index) = (self.body.local(ValType::I32), self.body.local(ValType::I32));
                self.body
                    .i(Instruction::LocalGet(*len))
                    .i(Instruction::I32Const(out_size as i32))
                    .i(Instruction::I32Mul)
                    .i(Instruction::Call(self.gen.types.imports + ALLOC))
                    .i(Instruction::LocalSet(out))
                    .i(Instruction::I32Const(0))
                    .i(Instruction::LocalSet(index))
                    .i(Instruction::Block(BlockType::Empty))
                    .i(Instruction::Loop(BlockType::Empty))
                    .i(Instruction::LocalGet(index))
                    .i(Instruction::LocalGet(*len))
                    .i(Instruction::I32GeU)
                    .i(Instruction::BrIf(1));
                let from = self.body.element_at(*ptr, index, in_size);
                let item = self.body.load(from, 0, of)?;
                let mut args = vec![(item, (**of).clone())];
                if own == 2 {
                    let (tag, bits) =
                        (self.body.local(ValType::I32), self.body.local(ValType::I64));
                    self.body
                        .i(Instruction::I32Const(1))
                        .i(Instruction::LocalSet(tag));
                    self.body
                        .i(Instruction::LocalGet(index))
                        .i(Instruction::I64ExtendI32U)
                        .i(Instruction::LocalSet(bits));
                    args.push((Loc::N(tag, bits), Shape::Num));
                }
                let answer = self.invoke(callee, args, &captures)?;
                let answer =
                    self.body
                        .coerce(&answer, &self.gen.shapes.results[callee].clone(), out_of)?;
                let to = self.body.element_at(out, index, out_size);
                self.body.store(to, 0, &answer, out_of)?;
                self.body
                    .i(Instruction::LocalGet(index))
                    .i(Instruction::I32Const(1))
                    .i(Instruction::I32Add)
                    .i(Instruction::LocalSet(index))
                    .i(Instruction::Br(0))
                    .i(Instruction::End)
                    .i(Instruction::End);
                Ok(Loc::L(out, *len))
            }
            Site::Scan(scan) => {
                let (list, list_shape) = self.record(value(0)?)?;
                let (Loc::L(ptr, len), Shape::List(of)) = (&list, &list_shape) else {
                    return Err(format!("{operator} of a value that is not a list"));
                };
                let (callee, captures) = callable(1)?;
                if self.gen.shapes.results[callee] != Shape::Bool {
                    return Err(format!("{operator}: a predicate that does not always answer a boolean"));
                }
                let size = memory(of)?.size();
                let own = self.gen.shapes.module.functions[callee].params.len() - captures.len();
                let (index, count) = (self.body.local(ValType::I32), self.body.local(ValType::I32));
                let (out, found) = (self.body.local(ValType::I32), self.body.local(ValType::I32));
                let element = self.body.fresh(of);
                let (tag, bits) = (self.body.local(ValType::I32), self.body.local(ValType::I64));
                let verdict = self.body.local(ValType::I32);
                self.body.i(Instruction::I32Const(0)).i(Instruction::LocalSet(count));
                self.body.i(Instruction::I32Const(0)).i(Instruction::LocalSet(found));
                self.body.i(Instruction::I32Const(1)).i(Instruction::LocalSet(tag));
                self.body.i(Instruction::I64Const(-1)).i(Instruction::LocalSet(bits));
                self.body
                    .i(Instruction::I32Const(i32::from(scan == Scan::All)))
                    .i(Instruction::LocalSet(verdict));
                if matches!(scan, Scan::Filter | Scan::Reject) {
                    self.body
                        .i(Instruction::LocalGet(*len))
                        .i(Instruction::I32Const(size as i32))
                        .i(Instruction::I32Mul)
                        .i(Instruction::Call(self.gen.types.imports + ALLOC))
                        .i(Instruction::LocalSet(out));
                }
                self.body
                    .i(Instruction::I32Const(0))
                    .i(Instruction::LocalSet(index))
                    .i(Instruction::Block(BlockType::Empty))
                    .i(Instruction::Loop(BlockType::Empty))
                    .i(Instruction::LocalGet(index))
                    .i(Instruction::LocalGet(*len))
                    .i(Instruction::I32GeU)
                    .i(Instruction::BrIf(1));
                let from = self.body.element_at(*ptr, index, size);
                let item = self.body.load(from, 0, of)?;
                let mut args = vec![(item.clone(), (**of).clone())];
                if own == 2 {
                    let (itag, ibits) = (self.body.local(ValType::I32), self.body.local(ValType::I64));
                    self.body.i(Instruction::I32Const(1)).i(Instruction::LocalSet(itag));
                    self.body
                        .i(Instruction::LocalGet(index))
                        .i(Instruction::I64ExtendI32U)
                        .i(Instruction::LocalSet(ibits));
                    args.push((Loc::N(itag, ibits), Shape::Num));
                }
                let answer = self.invoke(callee, args, &captures)?;
                let Loc::B(answer) = answer else {
                    return Err(format!("{operator}: a predicate that does not answer a boolean"));
                };
                self.body.i(Instruction::LocalGet(answer));
                if matches!(scan, Scan::Reject | Scan::All) {
                    self.body.i(Instruction::I32Eqz);
                }
                self.body.i(Instruction::If(BlockType::Empty));
                match scan {
                    Scan::Filter | Scan::Reject => {
                        let to = self.body.element_at(out, count, size);
                        self.body.store(to, 0, &item, of)?;
                        self.body
                            .i(Instruction::LocalGet(count))
                            .i(Instruction::I32Const(1))
                            .i(Instruction::I32Add)
                            .i(Instruction::LocalSet(count));
                    }
                    Scan::Count => {
                        self.body
                            .i(Instruction::LocalGet(count))
                            .i(Instruction::I32Const(1))
                            .i(Instruction::I32Add)
                            .i(Instruction::LocalSet(count));
                    }
                    Scan::Any => {
                        self.body.i(Instruction::I32Const(1)).i(Instruction::LocalSet(verdict));
                        self.body.i(Instruction::Br(2));
                    }
                    Scan::All => {
                        self.body.i(Instruction::I32Const(0)).i(Instruction::LocalSet(verdict));
                        self.body.i(Instruction::Br(2));
                    }
                    Scan::Find => {
                        self.body.assign(&element, &item);
                        self.body.i(Instruction::I32Const(1)).i(Instruction::LocalSet(found));
                        self.body.i(Instruction::Br(2));
                    }
                    Scan::FindIndex => {
                        self.body
                            .i(Instruction::LocalGet(index))
                            .i(Instruction::I64ExtendI32U)
                            .i(Instruction::LocalSet(bits));
                        self.body.i(Instruction::Br(2));
                    }
                }
                self.body
                    .i(Instruction::End)
                    .i(Instruction::LocalGet(index))
                    .i(Instruction::I32Const(1))
                    .i(Instruction::I32Add)
                    .i(Instruction::LocalSet(index))
                    .i(Instruction::Br(0))
                    .i(Instruction::End)
                    .i(Instruction::End);
                match scan {
                    Scan::Filter | Scan::Reject => Ok(Loc::L(out, count)),
                    Scan::Count => {
                        self.body
                            .i(Instruction::LocalGet(count))
                            .i(Instruction::I64ExtendI32U)
                            .i(Instruction::LocalSet(bits));
                        Ok(Loc::N(tag, bits))
                    }
                    Scan::Any | Scan::All => Ok(Loc::B(verdict)),
                    Scan::Find => match element {
                        Loc::O(inner_present, inner) => {
                            let both = self.body.local(ValType::I32);
                            self.body
                                .i(Instruction::LocalGet(found))
                                .i(Instruction::LocalGet(inner_present))
                                .i(Instruction::I32And)
                                .i(Instruction::LocalSet(both));
                            Ok(Loc::O(both, inner))
                        }
                        element => Ok(Loc::O(found, Box::new(element))),
                    },
                    Scan::FindIndex => Ok(Loc::N(tag, bits)),
                }
            }
            Site::Reduce { chunked } => {
                let (list, list_shape) = self.record(value(0)?)?;
                let (Loc::L(ptr, len), Shape::List(of)) = (&list, &list_shape) else {
                    return Err("a fold of a value that is not a list".to_string());
                };
                let (callee, captures) = callable(2)?;
                let result = self.gen.shapes.results[callee].clone();
                let size = memory(of)?.size();
                let (init, init_shape) = (self.loc(value(1)?)?, self.shape(value(1)?)?);
                let acc = self.body.fresh(shape);
                let start = self.body.coerce(&init, &init_shape, shape)?;
                self.body.assign(&acc, &start);
                let index = self.body.local(ValType::I32);
                if !chunked {
                    self.body
                        .i(Instruction::I32Const(0))
                        .i(Instruction::LocalSet(index))
                        .i(Instruction::Block(BlockType::Empty))
                        .i(Instruction::Loop(BlockType::Empty))
                        .i(Instruction::LocalGet(index))
                        .i(Instruction::LocalGet(*len))
                        .i(Instruction::I32GeU)
                        .i(Instruction::BrIf(1));
                    let from = self.body.element_at(*ptr, index, size);
                    let item = self.body.load(from, 0, of)?;
                    let answer = self.invoke(
                        callee,
                        vec![(acc.clone(), shape.clone()), (item, (**of).clone())],
                        &captures,
                    )?;
                    let next = self.body.coerce(&answer, &result, shape)?;
                    self.body.assign(&acc, &next);
                    self.body
                        .i(Instruction::LocalGet(index))
                        .i(Instruction::I32Const(1))
                        .i(Instruction::I32Add)
                        .i(Instruction::LocalSet(index))
                        .i(Instruction::Br(0))
                        .i(Instruction::End)
                        .i(Instruction::End);
                    return Ok(acc);
                }
                let (chunk_end, chunk) = (self.body.local(ValType::I32), self.body.fresh(shape));
                self.body
                    .i(Instruction::I32Const(0))
                    .i(Instruction::LocalSet(index))
                    .i(Instruction::Block(BlockType::Empty))
                    .i(Instruction::Loop(BlockType::Empty))
                    .i(Instruction::LocalGet(index))
                    .i(Instruction::LocalGet(*len))
                    .i(Instruction::I32GeU)
                    .i(Instruction::BrIf(1))
                    .i(Instruction::LocalGet(index))
                    .i(Instruction::I32Const(1024))
                    .i(Instruction::I32Add)
                    .i(Instruction::LocalTee(chunk_end))
                    .i(Instruction::LocalGet(*len))
                    .i(Instruction::LocalGet(chunk_end))
                    .i(Instruction::LocalGet(*len))
                    .i(Instruction::I32LtU)
                    .i(Instruction::Select)
                    .i(Instruction::LocalSet(chunk_end));
                let from = self.body.element_at(*ptr, index, size);
                let first = self.body.load(from, 0, of)?;
                let first = self.body.coerce(&first, of, shape)?;
                self.body.assign(&chunk, &first);
                self.body
                    .i(Instruction::LocalGet(index))
                    .i(Instruction::I32Const(1))
                    .i(Instruction::I32Add)
                    .i(Instruction::LocalSet(index))
                    .i(Instruction::Block(BlockType::Empty))
                    .i(Instruction::Loop(BlockType::Empty))
                    .i(Instruction::LocalGet(index))
                    .i(Instruction::LocalGet(chunk_end))
                    .i(Instruction::I32GeU)
                    .i(Instruction::BrIf(1));
                let from = self.body.element_at(*ptr, index, size);
                let item = self.body.load(from, 0, of)?;
                let answer = self.invoke(
                    callee,
                    vec![(chunk.clone(), shape.clone()), (item, (**of).clone())],
                    &captures,
                )?;
                let next = self.body.coerce(&answer, &result, shape)?;
                self.body.assign(&chunk, &next);
                self.body
                    .i(Instruction::LocalGet(index))
                    .i(Instruction::I32Const(1))
                    .i(Instruction::I32Add)
                    .i(Instruction::LocalSet(index))
                    .i(Instruction::Br(0))
                    .i(Instruction::End)
                    .i(Instruction::End);
                let answer = self.invoke(
                    callee,
                    vec![(acc.clone(), shape.clone()), (chunk.clone(), shape.clone())],
                    &captures,
                )?;
                let next = self.body.coerce(&answer, &result, shape)?;
                self.body.assign(&acc, &next);
                self.body
                    .i(Instruction::Br(0))
                    .i(Instruction::End)
                    .i(Instruction::End);
                Ok(acc)
            }
            Site::ObjectGet => {
                let (record, record_shape) = self.record(value(0)?)?;
                let Shape::Text(key) = self.shape(value(1)?)? else {
                    return Err("object/get of a key not written".to_string());
                };
                let (Loc::R(locs), Shape::Record(shapes)) = (&record, &record_shape) else {
                    return Err("object/get of a value that is not a record".to_string());
                };
                Ok(shapes
                    .iter()
                    .position(|(n, _)| *n == key)
                    .map(|k| locs[k].1.clone())
                    .unwrap_or(Loc::Unit))
            }
            Site::As => self.loc(value(0)?),
        }
    }
}

/// `a op b` over tagged numbers into `out`: ints checked as the walker checks them, anything else as floats.
fn tagged_arith(
    body: &mut Body,
    int_op: &Instruction<'static>,
    float_op: &Instruction<'static>,
    (ta, a): (u32, u32),
    (tb, b): (u32, u32),
    (ot, ob): (u32, u32),
) {
    use Instruction as I;
    let r = body.local(ValType::I64);
    body.i(I::LocalGet(ta))
        .i(I::LocalGet(tb))
        .i(I::I32And)
        .i(I::If(BlockType::Empty));
    match int_op {
        I::I64Mul => {
            body.i(I::LocalGet(a))
                .i(I::I64Const(-1))
                .i(I::I64Eq)
                .i(I::LocalGet(b))
                .i(I::I64Const(i64::MIN))
                .i(I::I64Eq)
                .i(I::I32And)
                .i(I::LocalGet(b))
                .i(I::I64Const(-1))
                .i(I::I64Eq)
                .i(I::LocalGet(a))
                .i(I::I64Const(i64::MIN))
                .i(I::I64Eq)
                .i(I::I32And)
                .i(I::I32Or);
            body.trap_if();
            body.i(I::LocalGet(a))
                .i(I::LocalGet(b))
                .i(I::I64Mul)
                .i(I::LocalSet(r));
            body.i(I::LocalGet(a))
                .i(I::I64Const(0))
                .i(I::I64Ne)
                .i(I::If(BlockType::Empty))
                .i(I::LocalGet(r))
                .i(I::LocalGet(a))
                .i(I::I64DivS)
                .i(I::LocalGet(b))
                .i(I::I64Ne);
            body.trap_if();
            body.i(I::End);
        }
        I::I64Sub => {
            body.i(I::LocalGet(a))
                .i(I::LocalGet(b))
                .i(I::I64Sub)
                .i(I::LocalSet(r));
            body.i(I::LocalGet(a))
                .i(I::LocalGet(b))
                .i(I::I64Xor)
                .i(I::LocalGet(a))
                .i(I::LocalGet(r))
                .i(I::I64Xor)
                .i(I::I64And)
                .i(I::I64Const(0))
                .i(I::I64LtS);
            body.trap_if();
        }
        _ => {
            body.i(I::LocalGet(a))
                .i(I::LocalGet(b))
                .i(I::I64Add)
                .i(I::LocalSet(r));
            body.i(I::LocalGet(a))
                .i(I::LocalGet(r))
                .i(I::I64Xor)
                .i(I::LocalGet(b))
                .i(I::LocalGet(r))
                .i(I::I64Xor)
                .i(I::I64And)
                .i(I::I64Const(0))
                .i(I::I64LtS);
            body.trap_if();
        }
    }
    body.i(I::I32Const(1))
        .i(I::LocalSet(ot))
        .i(I::LocalGet(r))
        .i(I::LocalSet(ob))
        .i(I::Else);
    for (t, v) in [(ta, a), (tb, b)] {
        body.i(I::LocalGet(v))
            .i(I::F64ConvertI64S)
            .i(I::LocalGet(v))
            .i(I::F64ReinterpretI64)
            .i(I::LocalGet(t))
            .i(I::Select);
    }
    body.i(float_op.clone())
        .i(I::I64ReinterpretF64)
        .i(I::LocalSet(ob))
        .i(I::I32Const(0))
        .i(I::LocalSet(ot))
        .i(I::End);
}

/// The module's own functions, in the order of their indices from [`ALLOC`] on.
fn helpers(types: &mut Types) -> Vec<(u32, Function)> {
    use Instruction as I;
    let (i32_, i64_, f64_) = (ValType::I32, ValType::I64, ValType::F64);
    let mut out = Vec::new();

    let mut alloc = Body::new(1);
    let (ptr, need) = (alloc.local(i32_), alloc.local(i32_));
    alloc
        .i(I::GlobalGet(HEAP))
        .i(I::LocalSet(ptr))
        .i(I::GlobalGet(HEAP))
        .i(I::LocalGet(0))
        .i(I::I32Add)
        .i(I::I32Const(7))
        .i(I::I32Add)
        .i(I::I32Const(-8))
        .i(I::I32And)
        .i(I::GlobalSet(HEAP))
        .i(I::GlobalGet(HEAP))
        .i(I::MemorySize(0))
        .i(I::I32Const(16))
        .i(I::I32Shl)
        .i(I::I32GtU)
        .i(I::If(BlockType::Empty))
        .i(I::GlobalGet(HEAP))
        .i(I::MemorySize(0))
        .i(I::I32Const(16))
        .i(I::I32Shl)
        .i(I::I32Sub)
        .i(I::I32Const(65535))
        .i(I::I32Add)
        .i(I::I32Const(16))
        .i(I::I32ShrU)
        .i(I::LocalTee(need))
        .i(I::MemorySize(0))
        .i(I::LocalGet(need))
        .i(I::MemorySize(0))
        .i(I::I32GtU)
        .i(I::Select)
        .i(I::MemoryGrow(0))
        .i(I::I32Const(-1))
        .i(I::I32Eq)
        .i(I::If(BlockType::Empty))
        .i(I::Unreachable)
        .i(I::End)
        .i(I::End)
        .i(I::LocalGet(ptr));
    out.push((types.of(vec![i32_], vec![i32_]), alloc.finish()));

    let mut to_float = Body::new(2);
    to_float
        .i(I::LocalGet(0))
        .i(I::If(BlockType::Result(f64_)))
        .i(I::LocalGet(1))
        .i(I::F64ConvertI64S)
        .i(I::Else)
        .i(I::LocalGet(1))
        .i(I::F64ReinterpretI64)
        .i(I::End);
    out.push((types.of(vec![i32_, i64_], vec![f64_]), to_float.finish()));

    let mut cmp = Body::new(4);
    let (fa, fb) = (cmp.local(f64_), cmp.local(f64_));
    cmp.i(I::LocalGet(0))
        .i(I::LocalGet(2))
        .i(I::I32And)
        .i(I::If(BlockType::Empty));
    cmp.i(I::LocalGet(1))
        .i(I::LocalGet(3))
        .i(I::I64GtS)
        .i(I::LocalGet(1))
        .i(I::LocalGet(3))
        .i(I::I64LtS)
        .i(I::I32Sub)
        .i(I::Return)
        .i(I::End);
    cmp.i(I::LocalGet(0))
        .i(I::LocalGet(2))
        .i(I::I32Or)
        .i(I::I32Eqz)
        .i(I::If(BlockType::Empty));
    cmp.i(I::LocalGet(1))
        .i(I::F64ReinterpretI64)
        .i(I::LocalSet(fa))
        .i(I::LocalGet(3))
        .i(I::F64ReinterpretI64)
        .i(I::LocalSet(fb));
    cmp.i(I::LocalGet(fa))
        .i(I::LocalGet(fa))
        .i(I::F64Ne)
        .i(I::LocalGet(fb))
        .i(I::LocalGet(fb))
        .i(I::F64Ne)
        .i(I::I32Or);
    cmp.trap_if();
    cmp.i(I::LocalGet(fa))
        .i(I::LocalGet(fb))
        .i(I::F64Gt)
        .i(I::LocalGet(fa))
        .i(I::LocalGet(fb))
        .i(I::F64Lt)
        .i(I::I32Sub)
        .i(I::Return)
        .i(I::End);
    cmp.i(I::LocalGet(0)).i(I::If(BlockType::Empty));
    cmp.i(I::LocalGet(1))
        .i(I::LocalGet(3))
        .i(I::F64ReinterpretI64)
        .i(I::Call(types.imports + INT_FLOAT_CMP))
        .i(I::Return)
        .i(I::End);
    cmp.i(I::I32Const(0))
        .i(I::LocalGet(3))
        .i(I::LocalGet(1))
        .i(I::F64ReinterpretI64)
        .i(I::Call(types.imports + INT_FLOAT_CMP))
        .i(I::I32Sub);
    out.push((
        types.of(vec![i32_, i64_, i32_, i64_], vec![i32_]),
        cmp.finish(),
    ));

    let mut int_float = Body::new(2);
    let (whole, rest) = (int_float.local(f64_), int_float.local(i64_));
    int_float.i(I::LocalGet(1)).i(I::LocalGet(1)).i(I::F64Ne);
    int_float.trap_if();
    int_float
        .i(I::LocalGet(1))
        .i(I::F64Const(9_223_372_036_854_775_808.0))
        .i(I::F64Ge)
        .i(I::If(BlockType::Empty))
        .i(I::I32Const(-1))
        .i(I::Return)
        .i(I::End);
    int_float
        .i(I::LocalGet(1))
        .i(I::F64Const(-9_223_372_036_854_775_808.0))
        .i(I::F64Lt)
        .i(I::If(BlockType::Empty))
        .i(I::I32Const(1))
        .i(I::Return)
        .i(I::End);
    int_float
        .i(I::LocalGet(1))
        .i(I::F64Trunc)
        .i(I::LocalTee(whole))
        .i(I::I64TruncF64S)
        .i(I::LocalSet(rest));
    int_float
        .i(I::LocalGet(0))
        .i(I::LocalGet(rest))
        .i(I::I64LtS)
        .i(I::If(BlockType::Empty))
        .i(I::I32Const(-1))
        .i(I::Return)
        .i(I::End);
    int_float
        .i(I::LocalGet(0))
        .i(I::LocalGet(rest))
        .i(I::I64GtS)
        .i(I::If(BlockType::Empty))
        .i(I::I32Const(1))
        .i(I::Return)
        .i(I::End);
    int_float
        .i(I::LocalGet(1))
        .i(I::LocalGet(whole))
        .i(I::F64Sub)
        .i(I::LocalSet(whole))
        .i(I::LocalGet(whole))
        .i(I::F64Const(0.0))
        .i(I::F64Lt)
        .i(I::LocalGet(whole))
        .i(I::F64Const(0.0))
        .i(I::F64Gt)
        .i(I::I32Sub);
    out.push((types.of(vec![i64_, f64_], vec![i32_]), int_float.finish()));

    let mut index = Body::new(2);
    let (f, i) = (index.local(f64_), index.local(i64_));
    index
        .i(I::LocalGet(0))
        .i(I::If(BlockType::Empty))
        .i(I::LocalGet(1))
        .i(I::LocalSet(i))
        .i(I::Else);
    index
        .i(I::LocalGet(1))
        .i(I::F64ReinterpretI64)
        .i(I::LocalSet(f));
    index
        .i(I::LocalGet(f))
        .i(I::LocalGet(f))
        .i(I::F64Trunc)
        .i(I::F64Sub)
        .i(I::F64Const(0.0))
        .i(I::F64Ne);
    index.trap_if();
    index
        .i(I::LocalGet(f))
        .i(I::F64Abs)
        .i(I::F64Const(9_007_199_254_740_992.0))
        .i(I::F64Gt);
    index.trap_if();
    index
        .i(I::LocalGet(f))
        .i(I::I64TruncF64S)
        .i(I::LocalSet(i))
        .i(I::End);
    index
        .i(I::LocalGet(i))
        .i(I::I64Const(0))
        .i(I::I64LtS)
        .i(I::LocalGet(i))
        .i(I::I64Const(4_294_967_295))
        .i(I::I64GtS)
        .i(I::I32Or);
    index.trap_if();
    index.i(I::LocalGet(i)).i(I::I32WrapI64);
    out.push((types.of(vec![i32_, i64_], vec![i32_]), index.finish()));

    for wanted_greater in [true, false] {
        let mut body = Body::new(2);
        body.i(I::LocalGet(0))
            .i(I::LocalGet(0))
            .i(I::F64Ne)
            .i(I::If(BlockType::Empty))
            .i(I::LocalGet(1))
            .i(I::Return)
            .i(I::End);
        body.i(I::LocalGet(1))
            .i(I::LocalGet(1))
            .i(I::F64Ne)
            .i(I::If(BlockType::Empty))
            .i(I::LocalGet(0))
            .i(I::Return)
            .i(I::End);
        body.i(I::LocalGet(0))
            .i(I::LocalGet(1))
            .i(I::F64Eq)
            .i(I::LocalGet(0))
            .i(I::I64ReinterpretF64)
            .i(I::LocalGet(1))
            .i(I::I64ReinterpretF64)
            .i(I::I64Ne)
            .i(I::I32And);
        body.trap_if();
        body.i(I::LocalGet(0))
            .i(I::LocalGet(1))
            .i(I::LocalGet(0))
            .i(I::LocalGet(1))
            .i(if wanted_greater { I::F64Ge } else { I::F64Le })
            .i(I::Select);
        out.push((types.of(vec![f64_, f64_], vec![f64_]), body.finish()));
    }

    let mut clamp = Body::new(6);
    clamp
        .i(I::LocalGet(0))
        .i(I::LocalGet(2))
        .i(I::I32And)
        .i(I::LocalGet(4))
        .i(I::I32And)
        .i(I::If(BlockType::Empty));
    clamp
        .i(I::I32Const(1))
        .i(I::LocalGet(1))
        .i(I::LocalGet(3))
        .i(I::LocalGet(1))
        .i(I::LocalGet(3))
        .i(I::I64GtS)
        .i(I::Select)
        .i(I::LocalTee(1))
        .i(I::LocalGet(5))
        .i(I::LocalGet(1))
        .i(I::LocalGet(5))
        .i(I::I64LtS)
        .i(I::Select)
        .i(I::Return)
        .i(I::End);
    clamp
        .i(I::I32Const(0))
        .i(I::LocalGet(0))
        .i(I::LocalGet(1))
        .i(I::Call(types.imports + NUM_F64))
        .i(I::LocalGet(2))
        .i(I::LocalGet(3))
        .i(I::Call(types.imports + NUM_F64))
        .i(I::Call(types.imports + FLOAT_MAX))
        .i(I::LocalGet(4))
        .i(I::LocalGet(5))
        .i(I::Call(types.imports + NUM_F64))
        .i(I::Call(types.imports + FLOAT_MIN))
        .i(I::I64ReinterpretF64);
    out.push((
        types.of(vec![i32_, i64_, i32_, i64_, i32_, i64_], vec![i32_, i64_]),
        clamp.finish(),
    ));

    let mut neg = Body::new(2);
    neg.i(I::LocalGet(0)).i(I::If(BlockType::Empty));
    neg.i(I::LocalGet(1)).i(I::I64Const(i64::MIN)).i(I::I64Eq);
    neg.trap_if();
    neg.i(I::I32Const(1))
        .i(I::I64Const(0))
        .i(I::LocalGet(1))
        .i(I::I64Sub)
        .i(I::Return)
        .i(I::End);
    neg.i(I::I32Const(0))
        .i(I::LocalGet(1))
        .i(I::F64ReinterpretI64)
        .i(I::F64Neg)
        .i(I::I64ReinterpretF64);
    out.push((types.of(vec![i32_, i64_], vec![i32_, i64_]), neg.finish()));

    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use orbital_core_base::ir::layout::Repr;

    #[test]
    fn the_emitter_version_carries_a_digest_of_its_source() {
        let (crate_version, digest) = VERSION.split_once('+').expect("crate version + source digest");
        assert_eq!(crate_version, env!("CARGO_PKG_VERSION"));
        assert_eq!(digest.len(), 16);
        assert!(digest.bytes().all(|b| b.is_ascii_hexdigit()));
    }
    use orbital_core_base::ir::step::{Block, Inst};

    fn module(insts: Vec<(Op, Repr)>) -> StepModule {
        let last = insts.len() as u32 - 1;
        StepModule {
            functions: vec![StepFunction {
                params: Vec::new(),
                captures: 0,
                blocks: vec![Block {
                    params: Vec::new(),
                    insts: insts
                        .into_iter()
                        .enumerate()
                        .map(|(k, (op, repr))| Inst {
                            result: ValueId(k as u32),
                            repr,
                            op,
                            source: k as u32,
                        })
                        .collect(),
                    terminator: Terminator::Return {
                        value: Arg::of(ValueId(last)),
                    },
                    steps: last + 1,
                }],
                types: Default::default(),
            }],
        }
    }

    #[test]
    fn a_blocks_charge_is_its_entry_count_and_steps_left_is_exported() {
        let module = module(vec![
            (Op::Number { value: 1.0 }, Repr::Number),
            (Op::Number { value: 2.0 }, Repr::Number),
        ]);
        assert_eq!(block_charges(&module), vec![2]);
        let wasm = compile_island(&module, &|_| None).expect("compiles").wasm;
        assert!(has(&wasm, "steps_left"));
    }

    fn has(wasm: &[u8], name: &str) -> bool {
        wasm.windows(name.len()).any(|w| w == name.as_bytes())
    }

    #[test]
    fn an_operator_not_lowered_is_imported() {
        let module = module(vec![
            (Op::Number { value: -4.0 }, Repr::Number),
            (
                Op::Call {
                    operator: "math/abs".to_string(),
                    args: vec![Arg::of(ValueId(0))],
                },
                Repr::Number,
            ),
        ]);
        let island = compile_island(&module, &|_| None).expect("math/abs compiles");
        for name in ["kernel", "pow", "call", "alloc", "run"] {
            assert!(has(&island.wasm, name), "{name}");
        }
    }

    #[test]
    fn a_string_read_is_held_and_its_operator_imported() {
        let mut module = module(vec![
            (
                Op::Read {
                    root: orbital_core_base::ir::expr::OirBindingRoot::Payload,
                    steps: Vec::new(),
                },
                Repr::Boxed,
            ),
            (
                Op::Call {
                    operator: "str/len".to_string(),
                    args: vec![Arg::of(ValueId(0))],
                },
                Repr::Number,
            ),
        ]);
        module.functions[0].types.insert(0, OirType::String);
        let island = compile_island(&module, &|_| None).expect("str/len compiles");
        for name in ["kernel", "call", "alloc"] {
            assert!(has(&island.wasm, name), "{name}");
        }
    }

    #[test]
    fn adding_two_strings_is_still_refused() {
        let read = || Op::Read {
            root: orbital_core_base::ir::expr::OirBindingRoot::Payload,
            steps: Vec::new(),
        };
        let mut module = module(vec![
            (read(), Repr::Boxed),
            (read(), Repr::Boxed),
            (
                Op::Call {
                    operator: "+".to_string(),
                    args: vec![Arg::of(ValueId(0)), Arg::of(ValueId(1))],
                },
                Repr::Number,
            ),
        ]);
        module.functions[0].types.insert(0, OirType::String);
        module.functions[0].types.insert(1, OirType::String);
        assert!(compile_island(&module, &|_| None).is_err());
    }

    fn string_read() -> Op {
        Op::Read {
            root: orbital_core_base::ir::expr::OirBindingRoot::Payload,
            steps: Vec::new(),
        }
    }

    #[test]
    fn equality_of_strings_goes_to_the_kernel() {
        let mut module = module(vec![
            (string_read(), Repr::Boxed),
            (string_read(), Repr::Boxed),
            (
                Op::Call {
                    operator: "=".to_string(),
                    args: vec![Arg::of(ValueId(0)), Arg::of(ValueId(1))],
                },
                Repr::Boxed,
            ),
        ]);
        module.functions[0].types.insert(0, OirType::String);
        module.functions[0].types.insert(1, OirType::String);
        let island = compile_island(&module, &|_| None).expect("= of strings compiles");
        assert!(has(&island.wasm, "call"));
    }

    #[test]
    fn splitting_a_string_on_a_literal_compiles() {
        let mut module = module(vec![
            (string_read(), Repr::Boxed),
            (Op::Text { value: ",".to_string() }, Repr::Boxed),
            (
                Op::Call {
                    operator: "str/split".to_string(),
                    args: vec![Arg::of(ValueId(0)), Arg::of(ValueId(1))],
                },
                Repr::Boxed,
            ),
        ]);
        module.functions[0].types.insert(0, OirType::String);
        let island = compile_island(&module, &|_| None).expect("str/split compiles");
        assert!(has(&island.wasm, "call"));
    }

    #[test]
    fn a_lambda_operator_not_lowered_is_refused() {
        let module = module(vec![
            (Op::Number { value: 1.0 }, Repr::Number),
            (
                Op::List {
                    items: vec![Arg::of(ValueId(0))],
                },
                Repr::Number,
            ),
            (
                Op::SiteCall {
                    operator: "array/filter".to_string(),
                    operands: vec![
                        SiteOperand::Value {
                            arg: Arg::of(ValueId(1)),
                            literal: false,
                        },
                        SiteOperand::Callable {
                            function: 0,
                            captures: Vec::new(),
                        },
                    ],
                },
                Repr::Number,
            ),
        ]);
        assert!(compile_island(&module, &|_| None).is_err());
    }
}
