//! The step engine (P-039): a step module run on registers, each operator called through its value entry; what it
//! does not run (an effect, a closure value) is refused at preparation and stays on the evaluator.
use std::borrow::Cow;

use orbital_core_base::error::OrbitalError;
use orbital_core_base::ir::expr::OirBinding;
use orbital_core_base::ir::layout::PathStep;
use orbital_core_base::ir::step::lower::{table_mode, RootLayouts};
use orbital_core_base::ir::step::{lower_step, Arg, Op, SiteOperand, StepModule, StepRefusal, Terminator};
use orbital_core_base::schema::sexpr::SExpression;
use orbital_core_base::value::{value_map_with_capacity, Value};

use super::context::BindingContext;
use super::operators::kind::OperatorKind;
use super::operators::{get_operator, CallSite, EvalResult};
use crate::lower::lower_sexpr;

pub fn step_of(expr: &SExpression) -> Result<StepModule, String> {
    let lowered = lower_sexpr(expr).map_err(|error| format!("lowering: {error}"))?;
    lower_step(&lowered, &RootLayouts::default(), &table_mode, &super::operators::operand_read).map_err(|refusal| refusal_name(&refusal))
}

pub fn refusal_name(refusal: &StepRefusal) -> String {
    match refusal {
        StepRefusal::Quoted(form) => format!("quoted code: {form}"),
        StepRefusal::FormOperator(name) => format!("form operator: {name}"),
        StepRefusal::NoMode(name) => format!("no evaluation mode: {name}"),
        StepRefusal::CollectionNode(kind) => format!("collection node: {kind}"),
        StepRefusal::Malformed(what) => format!("malformed: {what}"),
    }
}

enum Code {
    Null,
    Bool(bool),
    Number(f64),
    Text(Value),
    Read(String),
    Path {
        base: u32,
        segments: Vec<Cow<'static, str>>,
    },
    Copy(u32),
    Truth(u32),
    IsNull(u32),
    Call {
        operator: OperatorKind,
        args: Vec<Arg>,
    },
    Site {
        operator: OperatorKind,
        operands: Vec<Operand>,
    },
    List(Vec<Arg>),
    Record(Vec<(String, Arg)>),
}

enum Operand {
    Value { arg: Arg, literal: bool },
    Callable { function: u32, captures: Vec<Arg> },
}

struct Inst {
    result: u32,
    code: Code,
}

enum Exit {
    Jump { to: u32, args: Vec<(u32, Arg)> },
    Branch { condition: u32, then: u32, otherwise: u32 },
    Return(Arg),
}

struct Block {
    insts: Vec<Inst>,
    exit: Exit,
}

struct Function {
    params: Vec<u32>,
    own: usize,
    registers: usize,
    blocks: Vec<Block>,
}

pub struct Prepared {
    functions: Vec<Function>,
}

fn segments(steps: &[PathStep]) -> Result<Vec<Cow<'static, str>>, String> {
    steps
        .iter()
        .map(|step| match step {
            PathStep::Key { key } => Ok(Cow::Owned(key.clone())),
            PathStep::Index { index } => Ok(Cow::Owned(index.to_string())),
            PathStep::Length => Ok(Cow::Borrowed("length")),
            PathStep::Slot { slot } => Err(format!("a slot read (#{slot}) needs a typed register")),
        })
        .collect()
}

fn text(steps: &[PathStep]) -> Result<Vec<String>, String> {
    Ok(segments(steps)?.into_iter().map(Cow::into_owned).collect())
}

fn operator(name: &str) -> Result<OperatorKind, String> {
    get_operator(name).ok_or_else(|| format!("unknown operator {name}"))
}

impl Prepared {
    pub fn of(expr: &SExpression) -> Result<Prepared, String> {
        Prepared::from_module(&step_of(expr)?)
    }

    pub fn from_module(module: &StepModule) -> Result<Prepared, String> {
        let mut functions = Vec::with_capacity(module.functions.len());
        for function in &module.functions {
            let mut highest = 0u32;
            let mut see = |id: u32| highest = highest.max(id + 1);
            for (_, param) in &function.params {
                see(param.0);
            }
            let mut blocks = Vec::with_capacity(function.blocks.len());
            for block in &function.blocks {
                for (param, _) in &block.params {
                    see(param.0);
                }
                let mut insts = Vec::with_capacity(block.insts.len());
                for inst in &block.insts {
                    see(inst.result.0);
                    let code = match &inst.op {
                        Op::Null => Code::Null,
                        Op::Bool { value } => Code::Bool(*value),
                        Op::Number { value } => Code::Number(*value),
                        Op::Text { value } => Code::Text(Value::string(value.clone())),
                        Op::Read { root, steps } => Code::Read(OirBinding::new(root.clone(), text(steps)?).to_string()),
                        Op::Path { base, steps } => Code::Path {
                            base: base.0,
                            segments: segments(steps)?,
                        },
                        Op::Box { value } => Code::Copy(value.0),
                        Op::Truth { value } => Code::Truth(value.0),
                        Op::IsNull { value } => Code::IsNull(value.0),
                        Op::Call { operator: name, args } => Code::Call {
                            operator: operator(name)?,
                            args: args.clone(),
                        },
                        Op::SiteCall {
                            operator: name,
                            operands,
                        } => Code::Site {
                            operator: operator(name)?,
                            operands: operands
                                .iter()
                                .map(|operand| match operand {
                                    SiteOperand::Value { arg, literal } => Operand::Value {
                                        arg: *arg,
                                        literal: *literal,
                                    },
                                    SiteOperand::Callable { function, captures } => Operand::Callable {
                                        function: *function,
                                        captures: captures.clone(),
                                    },
                                })
                                .collect(),
                        },
                        Op::List { items } => Code::List(items.clone()),
                        Op::Record { fields } => Code::Record(fields.clone()),
                        Op::Effect { effect, .. } => {
                            return Err(match effect.as_ref() {
                                orbital_core_base::ir::effects::OirEffect::Custom { name, .. } => format!("effect {name}"),
                                other => format!("effect {}", other.kind()),
                            })
                        }
                        Op::HostEffect { head, .. } => return Err(format!("effect {head}")),
                        Op::Closure { .. } => return Err("closure value".to_string()),
                    };
                    insts.push(Inst {
                        result: inst.result.0,
                        code,
                    });
                }
                let exit = match &block.terminator {
                    Terminator::Return { value } => Exit::Return(*value),
                    Terminator::Branch {
                        condition,
                        then,
                        otherwise,
                    } => Exit::Branch {
                        condition: condition.0,
                        then: then.0,
                        otherwise: otherwise.0,
                    },
                    Terminator::Jump { to, args } => Exit::Jump {
                        to: to.0,
                        args: function.blocks[to.0 as usize]
                            .params
                            .iter()
                            .map(|(param, _)| param.0)
                            .zip(args.iter().copied())
                            .collect(),
                    },
                };
                blocks.push(Block { insts, exit });
            }
            functions.push(Function {
                params: function.params.iter().map(|(_, value)| value.0).collect(),
                own: function.params.len() - function.captures as usize,
                registers: highest as usize,
                blocks,
            });
        }
        Ok(Prepared { functions })
    }

    pub fn run(&self, ctx: &BindingContext) -> EvalResult {
        self.function(0, Vec::new(), &[], ctx)
    }

    fn function(&self, index: u32, given: Vec<Value>, captures: &[Value], ctx: &BindingContext) -> EvalResult {
        let function = &self.functions[index as usize];
        let mut registers: Vec<Value> = vec![Value::Null; function.registers];
        let mut given = given.into_iter();
        for (slot, param) in function.params.iter().enumerate() {
            registers[*param as usize] = if slot < function.own {
                given.next().unwrap_or(Value::Null)
            } else {
                captures[slot - function.own].clone()
            };
        }
        let mut at = 0usize;
        loop {
            let block = &function.blocks[at];
            for inst in &block.insts {
                let value = match &inst.code {
                    Code::Null => Value::Null,
                    Code::Bool(value) => Value::Bool(*value),
                    Code::Number(value) => orbital_core_base::value::literal_number(*value),
                    Code::Text(value) => value.clone(),
                    Code::Read(binding) => {
                        ctx.refuse_unread(binding)?;
                        match ctx.resolve_binding(binding) {
                            Some(value) => value,
                            None if binding.starts_with("@trait.") => Value::string(binding.clone()),
                            None => Value::Null,
                        }
                    }
                    Code::Path { base, segments } => registers[*base as usize]
                        .get_segments_owned(segments)
                        .unwrap_or(Value::Null),
                    Code::Copy(value) => registers[*value as usize].clone(),
                    Code::Truth(value) => Value::Bool(registers[*value as usize].boolean()?),
                    Code::IsNull(value) => Value::Bool(registers[*value as usize].is_null()),
                    Code::Call { operator, args } => {
                        let mut operands: Vec<Value> = args.iter().map(|arg| take(&mut registers, arg)).collect();
                        let site = Site {
                            engine: self,
                            ctx,
                            literal: &[],
                            callables: Vec::new(),
                        };
                        operator
                            .apply_values(&mut operands, &site, ctx)
                            .unwrap_or_else(|| Err(no_entry(operator)))?
                    }
                    Code::Site { operator, operands } => {
                        let mut literal = Vec::with_capacity(operands.len());
                        let mut evaluated = Vec::with_capacity(operands.len());
                        let mut callables = Vec::new();
                        for (position, operand) in operands.iter().enumerate() {
                            match operand {
                                Operand::Value { arg, literal: mark } => {
                                    literal.push(*mark);
                                    evaluated.push(take(&mut registers, arg));
                                }
                                Operand::Callable { function, captures } => {
                                    literal.push(false);
                                    callables.push((
                                        position,
                                        *function,
                                        captures.iter().map(|arg| take(&mut registers, arg)).collect(),
                                    ));
                                    evaluated.push(Value::Null);
                                }
                            }
                        }
                        let site = Site {
                            engine: self,
                            ctx,
                            literal: &literal,
                            callables,
                        };
                        operator
                            .apply_values(&mut evaluated, &site, ctx)
                            .unwrap_or_else(|| Err(no_entry(operator)))?
                    }
                    Code::List(items) => {
                        Value::array(items.iter().map(|arg| take(&mut registers, arg)).collect::<Vec<_>>())
                    }
                    Code::Record(fields) => {
                        let mut record = value_map_with_capacity(fields.len());
                        for (name, arg) in fields {
                            record.insert(name.as_str().into(), take(&mut registers, arg));
                        }
                        Value::object(record)
                    }
                };
                registers[inst.result as usize] = value;
            }
            match &block.exit {
                Exit::Return(value) => return Ok(take(&mut registers, value)),
                Exit::Branch {
                    condition,
                    then,
                    otherwise,
                } => {
                    at = if matches!(registers[*condition as usize], Value::Bool(true)) {
                        *then
                    } else {
                        *otherwise
                    } as usize;
                }
                Exit::Jump { to, args } => {
                    let passed: Vec<(u32, Value)> = args
                        .iter()
                        .map(|(param, arg)| (*param, take(&mut registers, arg)))
                        .collect();
                    for (param, value) in passed {
                        registers[param as usize] = value;
                    }
                    at = *to as usize;
                }
            }
        }
    }
}

fn take(registers: &mut [Value], arg: &Arg) -> Value {
    if arg.moved {
        std::mem::take(&mut registers[arg.value.0 as usize])
    } else {
        registers[arg.value.0 as usize].clone()
    }
}

fn no_entry(operator: &OperatorKind) -> OrbitalError {
    orbital_core_base::error::EvalError::UnknownOperator(format!("{operator:?} has no value entry")).into()
}

struct Site<'a> {
    engine: &'a Prepared,
    ctx: &'a BindingContext,
    literal: &'a [bool],
    callables: Vec<(usize, u32, Vec<Value>)>,
}

impl CallSite for Site<'_> {
    fn literal(&self, index: usize) -> bool {
        self.literal.get(index).copied().unwrap_or(false)
    }

    fn invoke(&self, index: usize, values: Vec<Value>) -> EvalResult {
        let Some((_, function, captures)) = self.callables.iter().find(|(position, _, _)| *position == index) else {
            return Err(orbital_core_base::error::EvalError::UnknownOperator(format!(
                "operand {index} is not a callable"
            ))
            .into());
        };
        self.engine.function(*function, values, captures, self.ctx)
    }
}
