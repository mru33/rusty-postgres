//! Set-returning function scan for `FROM` function calls.

use std::rc::Rc;

use rusty_funcs::{JsonRecordKind, RecordField, Registry, json_record_rows};
use rusty_planner::plan::{FunctionScanPlan, PlanColumn};
use rusty_types::datum::Datum;

use crate::error::ExecError;
use crate::exec::{Compiler, ExecNode};
use crate::expr::{CompiledExpr, Layout};
use crate::vector::Batch;

/// One compiled function call.
struct CompiledFunctionCall {
    name: String,
    args: Vec<CompiledExpr>,
    record: Option<CompiledRecordCall>,
}

/// One compiled JSON record conversion in a `FROM` item.
struct CompiledRecordCall {
    kind: JsonRecordKind,
    is_jsonb: bool,
    base: Option<CompiledExpr>,
    json: CompiledExpr,
    fields: Vec<RecordField>,
}

/// Evaluates one or more set-returning functions once and expands their
/// array results into rows.
struct FunctionScanNode {
    schema: Vec<PlanColumn>,
    types: Vec<u32>,
    functions: Vec<CompiledFunctionCall>,
    with_ordinality: bool,
    registry: Rc<Registry>,
    done: bool,
}

impl FunctionScanNode {
    fn evaluate(&self) -> Result<Vec<Vec<Datum>>, ExecError> {
        let batch = Batch::try_new_with_len(Vec::new(), 1)?;
        if self.functions.len() == 1
            && let Some(record) = &self.functions[0].record
        {
            let base = match &record.base {
                Some(base) => Some(base.eval(&batch)?.get(0).unwrap_or(Datum::Null)),
                None => None,
            };
            let json = record.json.eval(&batch)?.get(0).unwrap_or(Datum::Null);
            let mut rows = json_record_rows(
                record.kind,
                record.is_jsonb,
                &record.fields,
                base.as_ref(),
                &json,
            )
            .map_err(ExecError::Function)?;
            if self.with_ordinality {
                for (index, row) in rows.iter_mut().enumerate() {
                    row.push(Datum::Int8(i64::try_from(index + 1).unwrap_or(i64::MAX)));
                }
            }
            return Ok(rows);
        }
        let mut outputs: Vec<Vec<Datum>> = Vec::with_capacity(self.functions.len());
        for function in &self.functions {
            let mut args = Vec::with_capacity(function.args.len());
            for arg in &function.args {
                let vector = arg.eval(&batch)?;
                args.push(vector.get(0).unwrap_or(Datum::Null));
            }
            let result = self
                .registry
                .call(&function.name, &args)
                .map_err(ExecError::Function)?;
            let values = match result {
                Datum::Array(items) => items,
                Datum::Null => Vec::new(),
                other => vec![other],
            };
            outputs.push(values);
        }
        let row_count = outputs.iter().map(Vec::len).max().unwrap_or(0);
        let mut rows = Vec::with_capacity(row_count);
        for row_index in 0..row_count {
            let mut row = Vec::with_capacity(self.schema.len());
            for values in &outputs {
                row.push(values.get(row_index).cloned().unwrap_or(Datum::Null));
            }
            if self.with_ordinality {
                row.push(Datum::Int8(i64::try_from(row_index + 1).unwrap_or(i64::MAX)));
            }
            rows.push(row);
        }
        Ok(rows)
    }
}

impl ExecNode for FunctionScanNode {
    fn schema(&self) -> &[PlanColumn] {
        &self.schema
    }

    fn next_batch(&mut self) -> Option<Result<Batch, ExecError>> {
        if self.done {
            return None;
        }
        self.done = true;
        let result = self.evaluate().and_then(|rows| Batch::from_rows(&rows, &self.types));
        Some(result)
    }
}

/// Compiles a [`FunctionScanPlan`].
pub(crate) fn compile(
    compiler: &Compiler,
    node: &FunctionScanPlan,
) -> Result<Box<dyn ExecNode>, ExecError> {
    let layout = Layout::empty();
    let functions = node
        .functions
        .iter()
        .map(|call| {
            let args = call
                .args
                .iter()
                .map(|arg| compiler.expr(&layout, arg))
                .collect::<Result<Vec<_>, _>>()?;
            let record = call
                .record
                .as_ref()
                .map(|record| -> Result<CompiledRecordCall, ExecError> {
                    Ok(CompiledRecordCall {
                        kind: record.kind,
                        is_jsonb: record.is_jsonb,
                        base: record
                            .base
                            .as_ref()
                            .map(|base| compiler.expr(&layout, base))
                            .transpose()?,
                        json: compiler.expr(&layout, &record.json)?,
                        fields: record.fields.clone(),
                    })
                })
                .transpose()?;
            Ok(CompiledFunctionCall {
                name: call.name.clone(),
                args,
                record,
            })
        })
        .collect::<Result<Vec<_>, ExecError>>()?;
    Ok(Box::new(FunctionScanNode {
        schema: node.schema.clone(),
        types: node
            .schema
            .iter()
            .map(|column| column.type_oid)
            .collect(),
        functions,
        with_ordinality: node.with_ordinality,
        registry: compiler.registry(),
        done: false,
    }))
}
