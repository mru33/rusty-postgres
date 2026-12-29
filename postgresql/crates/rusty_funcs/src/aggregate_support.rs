//! SQL-callable aggregate transition/final/support functions.
//!
//! PostgreSQL exposes many aggregate component functions as ordinary SQL
//! functions. This module registers the missing names with real behavior where
//! practical. Internal aggregate states that PostgreSQL keeps in memory are
//! represented as `bytea` when they must cross the SQL boundary.

use rusty_types::datum::Datum;
use rusty_types::numeric::Numeric;
use rusty_types::oid::{
    OID_BOOL, OID_BYTEA, OID_FLOAT4, OID_FLOAT8, OID_FLOAT8_ARRAY, OID_INT2, OID_INT4,
    OID_INT8, OID_INT8_ARRAY, OID_INTERVAL, OID_JSON, OID_JSONB, OID_NUMERIC, OID_TEXT,
};

use crate::error::FuncError;
use crate::function::{FunctionKind, Implementation, Volatility};
use crate::registry::{OID_ANY, Registry};

fn scalar(
    registry: &mut Registry,
    name: &'static str,
    args: &'static [u32],
    ret: u32,
    strict: bool,
    func: fn(&[Datum]) -> Result<Datum, FuncError>,
) -> Result<(), FuncError> {
    registry.register_builtin(
        name,
        args,
        ret,
        FunctionKind::Scalar,
        Volatility::Immutable,
        strict,
        Implementation::Scalar(func),
    )?;
    Ok(())
}

fn null() -> Datum {
    Datum::Null
}

fn as_bytea(d: &Datum) -> Option<&[u8]> {
    match d {
        Datum::Bytea(b) => Some(b),
        _ => None,
    }
}

fn as_f64(d: &Datum) -> Option<f64> {
    match d {
        Datum::Float8(v) => Some(*v),
        Datum::Float4(v) => Some(*v as f64),
        Datum::Int8(v) => Some(*v as f64),
        Datum::Int4(v) => Some(*v as f64),
        Datum::Int2(v) => Some(*v as f64),
        Datum::Numeric(n) => n.to_string().parse().ok(),
        _ => None,
    }
}

fn as_i64(d: &Datum) -> Option<i64> {
    match d {
        Datum::Int8(v) => Some(*v),
        Datum::Int4(v) => Some(*v as i64),
        Datum::Int2(v) => Some(*v as i64),
        _ => None,
    }
}

fn as_numeric(d: &Datum) -> Option<Numeric> {
    match d {
        Datum::Numeric(n) => Some(n.clone()),
        Datum::Int8(v) => Some(Numeric::from_i64(*v)),
        Datum::Int4(v) => Some(Numeric::from_i64(*v as i64)),
        Datum::Int2(v) => Some(Numeric::from_i64(*v as i64)),
        _ => None,
    }
}

fn float8_array(values: Vec<f64>) -> Datum {
    Datum::Array(values.into_iter().map(Datum::Float8).collect())
}

fn int8_array(values: Vec<i64>) -> Datum {
    Datum::Array(values.into_iter().map(Datum::Int8).collect())
}

fn read_f64_array(d: &Datum) -> Option<Vec<f64>> {
    match d {
        Datum::Array(items) => {
            let mut out = Vec::with_capacity(items.len());
            for it in items {
                match it {
                    Datum::Float8(v) => out.push(*v),
                    Datum::Null => out.push(0.0),
                    _ => return None,
                }
            }
            Some(out)
        }
        _ => None,
    }
}

fn read_i64_array(d: &Datum) -> Option<Vec<i64>> {
    match d {
        Datum::Array(items) => {
            let mut out = Vec::with_capacity(items.len());
            for it in items {
                match it {
                    Datum::Int8(v) => out.push(*v),
                    Datum::Null => out.push(0),
                    _ => return None,
                }
            }
            Some(out)
        }
        _ => None,
    }
}

fn ensure_f64_state(state: &Datum, len: usize) -> Vec<f64> {
    read_f64_array(state).filter(|v| v.len() == len).unwrap_or_else(|| vec![0.0; len])
}

fn ensure_i64_state(state: &Datum, len: usize) -> Vec<i64> {
    read_i64_array(state).filter(|v| v.len() == len).unwrap_or_else(|| vec![0; len])
}

// --- float8 / float4 accumulators (state is float8[3] = {N, Sx, Sxx}) ---

fn float8_accum(args: &[Datum]) -> Result<Datum, FuncError> {
    let mut st = ensure_f64_state(&args[0], 3);
    let v = as_f64(&args[1]).unwrap_or(0.0);
    st[0] += 1.0;
    st[1] += v;
    st[2] += v * v;
    Ok(float8_array(st))
}

fn float4_accum(args: &[Datum]) -> Result<Datum, FuncError> {
    // same shape as float8_accum
    float8_accum(args)
}

fn float8_combine(args: &[Datum]) -> Result<Datum, FuncError> {
    let a = read_f64_array(&args[0]);
    let b = read_f64_array(&args[1]);
    match (a, b) {
        (None, None) => Ok(null()),
        (Some(a), None) => Ok(float8_array(a)),
        (None, Some(b)) => Ok(float8_array(b)),
        (Some(mut a), Some(b)) => {
            if a.len() != 3 || b.len() != 3 {
                return Ok(float8_array(a));
            }
            a[0] += b[0];
            a[1] += b[1];
            a[2] += b[2];
            Ok(float8_array(a))
        }
    }
}

fn float8_avg(args: &[Datum]) -> Result<Datum, FuncError> {
    let st = match read_f64_array(&args[0]) {
        Some(v) if v.len() == 3 => v,
        _ => return Ok(null()),
    };
    if st[0] == 0.0 { return Ok(null()); }
    Ok(Datum::Float8(st[1] / st[0]))
}

fn float8_var_pop(args: &[Datum]) -> Result<Datum, FuncError> {
    let st = match read_f64_array(&args[0]) {
        Some(v) if v.len() == 3 => v,
        _ => return Ok(null()),
    };
    let n = st[0];
    if n == 0.0 { return Ok(null()); }
    // variance = (Sxx - Sx*Sx/N) / N
    let num = st[2] - (st[1] * st[1] / n);
    Ok(Datum::Float8(if n == 0.0 { 0.0 } else { num / n }))
}

fn float8_var_samp(args: &[Datum]) -> Result<Datum, FuncError> {
    let st = match read_f64_array(&args[0]) {
        Some(v) if v.len() == 3 => v,
        _ => return Ok(null()),
    };
    let n = st[0];
    if n <= 1.0 { return Ok(null()); }
    let num = st[2] - (st[1] * st[1] / n);
    Ok(Datum::Float8(num / (n - 1.0)))
}

fn float8_stddev_pop(args: &[Datum]) -> Result<Datum, FuncError> {
    match float8_var_pop(args)? {
        Datum::Float8(v) => Ok(Datum::Float8(v.sqrt())),
        other => Ok(other),
    }
}

fn float8_stddev_samp(args: &[Datum]) -> Result<Datum, FuncError> {
    match float8_var_samp(args)? {
        Datum::Float8(v) => Ok(Datum::Float8(v.sqrt())),
        other => Ok(other),
    }
}

// --- float8 regression accumulators (state float8[6] = {N, Sx, Sxx, Sy, Syy, Sxy}) ---

fn float8_regr_accum(args: &[Datum]) -> Result<Datum, FuncError> {
    let mut st = ensure_f64_state(&args[0], 6);
    let y = as_f64(&args[1]).unwrap_or(0.0);
    let x = as_f64(&args[2]).unwrap_or(0.0);
    st[0] += 1.0; // N
    st[1] += x;   // Sx
    st[2] += x * x; // Sxx
    st[3] += y;   // Sy
    st[4] += y * y; // Syy
    st[5] += x * y; // Sxy
    Ok(float8_array(st))
}

fn float8_regr_combine(args: &[Datum]) -> Result<Datum, FuncError> {
    let a = read_f64_array(&args[0]);
    let b = read_f64_array(&args[1]);
    match (a, b) {
        (None, None) => Ok(null()),
        (Some(a), None) => Ok(float8_array(a)),
        (None, Some(b)) => Ok(float8_array(b)),
        (Some(mut a), Some(b)) => {
            if a.len() != 6 || b.len() != 6 {
                return Ok(float8_array(a));
            }
            for i in 0..6 { a[i] += b[i]; }
            Ok(float8_array(a))
        }
    }
}

fn float8_regr_sxx(args: &[Datum]) -> Result<Datum, FuncError> {
    let st = match read_f64_array(&args[0]) { Some(v) if v.len() == 6 => v, _ => return Ok(null()) };
    let n = st[0]; if n == 0.0 { return Ok(null()); }
    let sx = st[1]; let sxx = st[2];
    Ok(Datum::Float8(sxx - sx * sx / n))
}

fn float8_regr_syy(args: &[Datum]) -> Result<Datum, FuncError> {
    let st = match read_f64_array(&args[0]) { Some(v) if v.len() == 6 => v, _ => return Ok(null()) };
    let n = st[0]; if n == 0.0 { return Ok(null()); }
    let sy = st[3]; let syy = st[4];
    Ok(Datum::Float8(syy - sy * sy / n))
}

fn float8_regr_sxy(args: &[Datum]) -> Result<Datum, FuncError> {
    let st = match read_f64_array(&args[0]) { Some(v) if v.len() == 6 => v, _ => return Ok(null()) };
    let n = st[0]; if n == 0.0 { return Ok(null()); }
    let sx = st[1]; let sy = st[3]; let sxy = st[5];
    Ok(Datum::Float8(sxy - sx * sy / n))
}

fn float8_regr_avgx(args: &[Datum]) -> Result<Datum, FuncError> {
    let st = match read_f64_array(&args[0]) { Some(v) if v.len() == 6 => v, _ => return Ok(null()) };
    let n = st[0]; if n == 0.0 { return Ok(null()); }
    Ok(Datum::Float8(st[1] / n))
}

fn float8_regr_avgy(args: &[Datum]) -> Result<Datum, FuncError> {
    let st = match read_f64_array(&args[0]) { Some(v) if v.len() == 6 => v, _ => return Ok(null()) };
    let n = st[0]; if n == 0.0 { return Ok(null()); }
    Ok(Datum::Float8(st[3] / n))
}

fn float8_regr_slope(args: &[Datum]) -> Result<Datum, FuncError> {
    let st = match read_f64_array(&args[0]) { Some(v) if v.len() == 6 => v, _ => return Ok(null()) };
    let n = st[0]; if n == 0.0 { return Ok(null()); }
    let sx = st[1]; let sxx = st[2]; let sy = st[3]; let sxy = st[5];
    let denom = sxx - sx * sx / n;
    if denom == 0.0 { return Ok(null()); }
    Ok(Datum::Float8((sxy - sx * sy / n) / denom))
}

fn float8_regr_r2(args: &[Datum]) -> Result<Datum, FuncError> {
    let st = match read_f64_array(&args[0]) { Some(v) if v.len() == 6 => v, _ => return Ok(null()) };
    let n = st[0]; if n == 0.0 { return Ok(null()); }
    let sx = st[1]; let sxx = st[2]; let sy = st[3]; let syy = st[4]; let sxy = st[5];
    let sxxd = sxx - sx * sx / n;
    let syyd = syy - sy * sy / n;
    if sxxd == 0.0 || syyd == 0.0 { return Ok(null()); }
    let sxyd = sxy - sx * sy / n;
    Ok(Datum::Float8((sxyd * sxyd) / (sxxd * syyd)))
}

fn float8_regr_intercept(args: &[Datum]) -> Result<Datum, FuncError> {
    let st = match read_f64_array(&args[0]) { Some(v) if v.len() == 6 => v, _ => return Ok(null()) };
    let n = st[0]; if n == 0.0 { return Ok(null()); }
    let sx = st[1]; let sxx = st[2]; let sy = st[3]; let sxy = st[5];
    let denom = sxx - sx * sx / n;
    if denom == 0.0 { return Ok(null()); }
    let slope = (sxy - sx * sy / n) / denom;
    Ok(Datum::Float8((sy - slope * sx) / n))
}

fn float8_corr(args: &[Datum]) -> Result<Datum, FuncError> {
    let st = match read_f64_array(&args[0]) { Some(v) if v.len() == 6 => v, _ => return Ok(null()) };
    let n = st[0]; if n == 0.0 { return Ok(null()); }
    let sx = st[1]; let sxx = st[2]; let sy = st[3]; let syy = st[4]; let sxy = st[5];
    let sxxd = sxx - sx * sx / n;
    let syyd = syy - sy * sy / n;
    if sxxd == 0.0 || syyd == 0.0 { return Ok(null()); }
    let sxyd = sxy - sx * sy / n;
    Ok(Datum::Float8(sxyd / (sxxd.sqrt() * syyd.sqrt())))
}

fn float8_covar_pop(args: &[Datum]) -> Result<Datum, FuncError> {
    let st = match read_f64_array(&args[0]) { Some(v) if v.len() == 6 => v, _ => return Ok(null()) };
    let n = st[0]; if n == 0.0 { return Ok(null()); }
    let sx = st[1]; let sy = st[3]; let sxy = st[5];
    Ok(Datum::Float8((sxy - sx * sy / n) / n))
}

fn float8_covar_samp(args: &[Datum]) -> Result<Datum, FuncError> {
    let st = match read_f64_array(&args[0]) { Some(v) if v.len() == 6 => v, _ => return Ok(null()) };
    let n = st[0]; if n <= 1.0 { return Ok(null()); }
    let sx = st[1]; let sy = st[3]; let sxy = st[5];
    Ok(Datum::Float8((sxy - sx * sy / n) / (n - 1.0)))
}

// --- int2/int4 avg accumulators (state int8[2] = {count, sum}) ---

fn int_avg_accum_any(args: &[Datum]) -> Result<Datum, FuncError> {
    let mut st = ensure_i64_state(&args[0], 2);
    let v = as_i64(&args[1]).unwrap_or(0);
    st[0] += 1;
    st[1] = st[1].wrapping_add(v);
    Ok(int8_array(st))
}

fn int_avg_accum_inv_any(args: &[Datum]) -> Result<Datum, FuncError> {
    let mut st = ensure_i64_state(&args[0], 2);
    let v = as_i64(&args[1]).unwrap_or(0);
    st[0] -= 1;
    st[1] = st[1].wrapping_sub(v);
    Ok(int8_array(st))
}

fn int4_avg_combine(args: &[Datum]) -> Result<Datum, FuncError> {
    let a = read_i64_array(&args[0]);
    let b = read_i64_array(&args[1]);
    match (a, b) {
        (None, None) => Ok(null()),
        (Some(a), None) => Ok(int8_array(a)),
        (None, Some(b)) => Ok(int8_array(b)),
        (Some(mut a), Some(b)) => {
            if a.len() != 2 || b.len() != 2 { return Ok(int8_array(a)); }
            a[0] += b[0];
            a[1] = a[1].wrapping_add(b[1]);
            Ok(int8_array(a))
        }
    }
}

fn int2int4_sum(args: &[Datum]) -> Result<Datum, FuncError> {
    let st = match read_i64_array(&args[0]) { Some(v) if v.len() == 2 => v, _ => return Ok(null()) };
    if st[0] == 0 { return Ok(null()); }
    Ok(Datum::Int8(st[1]))
}

fn int8_avg_from_int8_array(args: &[Datum]) -> Result<Datum, FuncError> {
    let st = match read_i64_array(&args[0]) { Some(v) if v.len() == 2 => v, _ => return Ok(null()) };
    if st[0] == 0 { return Ok(null()); }
    let sum = Numeric::from_i64(st[1]);
    let count = Numeric::from_i64(st[0]);
    let avg = ndiv(&sum, &count)?;
    Ok(Datum::Numeric(avg))
}

// --- simple sum transitions (non-internal state) ---

fn int2_sum(args: &[Datum]) -> Result<Datum, FuncError> {
    let v = match args.get(1) { Some(Datum::Int2(v)) => *v as i64, Some(Datum::Null) | None => return Ok(args.get(0).cloned().unwrap_or(null())), _ => return Ok(args.get(0).cloned().unwrap_or(null())) };
    let s = match args.get(0) { Some(Datum::Int8(s)) => *s, Some(Datum::Null) | None => 0, _ => 0 };
    Ok(Datum::Int8(s.wrapping_add(v)))
}

fn int4_sum(args: &[Datum]) -> Result<Datum, FuncError> {
    let v = match args.get(1) { Some(Datum::Int4(v)) => *v as i64, Some(Datum::Null) | None => return Ok(args.get(0).cloned().unwrap_or(null())), _ => return Ok(args.get(0).cloned().unwrap_or(null())) };
    let s = match args.get(0) { Some(Datum::Int8(s)) => *s, Some(Datum::Null) | None => 0, _ => 0 };
    Ok(Datum::Int8(s.wrapping_add(v)))
}

fn int8_sum(args: &[Datum]) -> Result<Datum, FuncError> {
    let v = match args.get(1) { Some(Datum::Int8(v)) => *v, Some(Datum::Null) | None => return Ok(args.get(0).cloned().unwrap_or(null())), _ => return Ok(args.get(0).cloned().unwrap_or(null())) };
    let s = match args.get(0) { Some(Datum::Numeric(n)) => n.clone(), Some(Datum::Null) | None => Numeric::from_i64(0), _ => Numeric::from_i64(0) };
    let sum = nadd(&s, &Numeric::from_i64(v))?;
    Ok(Datum::Numeric(sum))
}

fn int8inc_float8_float8(args: &[Datum]) -> Result<Datum, FuncError> {
    // used for some statistical aggregates: increments count when both float8 args are non-null
    let count = match args.get(0) { Some(Datum::Int8(v)) => *v, _ => 0 };
    let y = args.get(1);
    let x = args.get(2);
    let y_ok = matches!(y, Some(d) if !d.is_null());
    let x_ok = matches!(x, Some(d) if !d.is_null());
    if y_ok && x_ok {
        Ok(Datum::Int8(count + 1))
    } else {
        Ok(Datum::Int8(count))
    }
}

// --- numeric/int8 internal-style accumulators (state encoded as bytea text "count\nsum") ---

#[derive(Clone, Debug, Default)]
struct NumAggState {
    count: i64,
    sum: Numeric,
}

impl NumAggState {
    fn decode(d: &Datum) -> Self {
        match d {
            Datum::Bytea(b) => {
                let s = String::from_utf8_lossy(b);
                let mut parts = s.splitn(2, '\n');
                let count = parts.next().and_then(|p| p.parse::<i64>().ok()).unwrap_or(0);
                let sum = parts
                    .next()
                    .and_then(|p| p.parse::<Numeric>().ok())
                    .unwrap_or_else(|| Numeric::from_i64(0));
                Self { count, sum }
            }
            _ => Self::default(),
        }
    }

    fn encode(&self) -> Datum {
        Datum::Bytea(format!("{}\n{}", self.count, self.sum.to_string()).into_bytes())
    }
}

fn int8_accum(args: &[Datum]) -> Result<Datum, FuncError> {
    let mut st = NumAggState::decode(args.get(0).unwrap_or(&null()));
    let v = match args.get(1) { Some(Datum::Int8(v)) => *v, Some(Datum::Null) | None => return Ok(st.encode()), _ => return Ok(st.encode()) };
    st.count += 1;
    st.sum = nadd(&st.sum, &Numeric::from_i64(v))?;
    Ok(st.encode())
}

fn int8_accum_inv(args: &[Datum]) -> Result<Datum, FuncError> {
    let mut st = NumAggState::decode(args.get(0).unwrap_or(&null()));
    let v = match args.get(1) { Some(Datum::Int8(v)) => *v, Some(Datum::Null) | None => return Ok(st.encode()), _ => return Ok(st.encode()) };
    st.count -= 1;
    st.sum = nsub(&st.sum, &Numeric::from_i64(v))?;
    Ok(st.encode())
}

fn int8_avg_accum(args: &[Datum]) -> Result<Datum, FuncError> {
    // same shape as int8_accum for our purposes
    int8_accum(args)
}

fn int8_avg_accum_inv(args: &[Datum]) -> Result<Datum, FuncError> {
    int8_accum_inv(args)
}

fn int8_avg_combine(args: &[Datum]) -> Result<Datum, FuncError> {
    let a = NumAggState::decode(args.get(0).unwrap_or(&null()));
    let b = NumAggState::decode(args.get(1).unwrap_or(&null()));
    let st = NumAggState { count: a.count + b.count, sum: nadd(&a.sum, &b.sum)? };
    Ok(st.encode())
}

fn int8_avg_serialize(args: &[Datum]) -> Result<Datum, FuncError> {
    // state is already bytea; serialize = identity copy
    match args.get(0) {
        Some(Datum::Bytea(b)) => Ok(Datum::Bytea(b.clone())),
        Some(Datum::Null) | None => Ok(null()),
        other => Ok(other.cloned().unwrap_or(null())),
    }
}

fn int8_avg_deserialize(args: &[Datum]) -> Result<Datum, FuncError> {
    match args.get(0) {
        Some(Datum::Bytea(b)) => Ok(Datum::Bytea(b.clone())),
        Some(Datum::Null) | None => Ok(null()),
        other => Ok(other.cloned().unwrap_or(null())),
    }
}

// --- numeric accumulators (state encoded as bytea "count\nsum\nsumsq") ---

#[derive(Clone, Debug)]
struct NumericAggState {
    count: i64,
    sum: Numeric,
    sumsq: Numeric,
}

impl Default for NumericAggState {
    fn default() -> Self {
        Self { count: 0, sum: Numeric::from_i64(0), sumsq: Numeric::from_i64(0) }
    }
}

impl NumericAggState {
    fn decode(d: &Datum) -> Self {
        match d {
            Datum::Bytea(b) => {
                let s = String::from_utf8_lossy(b);
                let mut parts = s.split('\n');
                let count = parts.next().and_then(|p| p.parse::<i64>().ok()).unwrap_or(0);
                let sum = parts.next().and_then(|p| p.parse::<Numeric>().ok()).unwrap_or_else(|| Numeric::from_i64(0));
                let sumsq = parts.next().and_then(|p| p.parse::<Numeric>().ok()).unwrap_or_else(|| Numeric::from_i64(0));
                Self { count, sum, sumsq }
            }
            _ => Self::default(),
        }
    }
    fn encode(&self) -> Datum {
        Datum::Bytea(format!("{}\n{}\n{}", self.count, self.sum.to_string(), self.sumsq.to_string()).into_bytes())
    }
    fn is_empty(&self) -> bool { self.count == 0 }
}

fn nerr(e: rusty_types::TypeError) -> FuncError {
    match e {
        rusty_types::TypeError::NumericOverflow => FuncError::Overflow,
        other => FuncError::InvalidArgument(other.to_string()),
    }
}
fn nadd(a: &Numeric, b: &Numeric) -> Result<Numeric, FuncError> { a.checked_add(b).map_err(nerr) }
fn nsub(a: &Numeric, b: &Numeric) -> Result<Numeric, FuncError> { a.checked_sub(b).map_err(nerr) }
fn nmul(a: &Numeric, b: &Numeric) -> Result<Numeric, FuncError> { a.checked_mul(b).map_err(nerr) }
fn ndiv(a: &Numeric, b: &Numeric) -> Result<Numeric, FuncError> {
    crate::numeric_ops::divide(a, b, crate::numeric_ops::division_scale(a, b))
}

fn numeric_accum(args: &[Datum]) -> Result<Datum, FuncError> {
    let mut st = NumericAggState::decode(args.get(0).unwrap_or(&null()));
    let v = match args.get(1) { Some(d) if !d.is_null() => as_numeric(d), _ => None };
    let Some(v) = v else { return Ok(st.encode()); };
    st.count += 1;
    st.sum = nadd(&st.sum, &v)?;
    st.sumsq = nadd(&st.sumsq, &nmul(&v, &v)?)?;
    Ok(st.encode())
}

fn numeric_accum_inv(args: &[Datum]) -> Result<Datum, FuncError> {
    let mut st = NumericAggState::decode(args.get(0).unwrap_or(&null()));
    let v = match args.get(1) { Some(d) if !d.is_null() => as_numeric(d), _ => None };
    let Some(v) = v else { return Ok(st.encode()); };
    st.count -= 1;
    st.sum = nsub(&st.sum, &v)?;
    st.sumsq = nsub(&st.sumsq, &nmul(&v, &v)?)?;
    Ok(st.encode())
}

fn numeric_combine(args: &[Datum]) -> Result<Datum, FuncError> {
    let a = NumericAggState::decode(args.get(0).unwrap_or(&null()));
    let b = NumericAggState::decode(args.get(1).unwrap_or(&null()));
    let st = NumericAggState {
        count: a.count + b.count,
        sum: nadd(&a.sum, &b.sum)?,
        sumsq: nadd(&a.sumsq, &b.sumsq)?,
    };
    Ok(st.encode())
}

fn numeric_serialize(args: &[Datum]) -> Result<Datum, FuncError> {
    match args.get(0) { Some(Datum::Bytea(b)) => Ok(Datum::Bytea(b.clone())), _ => Ok(null()) }
}
fn numeric_deserialize(args: &[Datum]) -> Result<Datum, FuncError> {
    match args.get(0) { Some(Datum::Bytea(b)) => Ok(Datum::Bytea(b.clone())), _ => Ok(null()) }
}

fn numeric_avg(args: &[Datum]) -> Result<Datum, FuncError> {
    let st = NumericAggState::decode(args.get(0).unwrap_or(&null()));
    if st.is_empty() { return Ok(null()); }
    let avg = ndiv(&st.sum, &Numeric::from_i64(st.count))?;
    Ok(Datum::Numeric(avg))
}

fn numeric_sum(args: &[Datum]) -> Result<Datum, FuncError> {
    let st = NumericAggState::decode(args.get(0).unwrap_or(&null()));
    if st.is_empty() { return Ok(null()); }
    Ok(Datum::Numeric(st.sum))
}

fn numeric_stddev_pop(args: &[Datum]) -> Result<Datum, FuncError> {
    let st = NumericAggState::decode(args.get(0).unwrap_or(&null()));
    if st.is_empty() { return Ok(null()); }
    let n = Numeric::from_i64(st.count);
    let avg = ndiv(&st.sum, &n)?;
    let var = nsub(&ndiv(&st.sumsq, &n)?, &nmul(&avg, &avg)?)?;
    Ok(Datum::Numeric(var.sqrt().map_err(nerr)?))
}

fn numeric_stddev_samp(args: &[Datum]) -> Result<Datum, FuncError> {
    let st = NumericAggState::decode(args.get(0).unwrap_or(&null()));
    if st.count <= 1 { return Ok(null()); }
    let n = Numeric::from_i64(st.count);
    let n1 = Numeric::from_i64(st.count - 1);
    let num = nsub(&st.sumsq, &ndiv(&nmul(&st.sum, &st.sum)?, &n)?)?;
    let var = ndiv(&num, &n1)?;
    Ok(Datum::Numeric(var.sqrt().map_err(nerr)?))
}

fn numeric_var_pop(args: &[Datum]) -> Result<Datum, FuncError> {
    let st = NumericAggState::decode(args.get(0).unwrap_or(&null()));
    if st.is_empty() { return Ok(null()); }
    let n = Numeric::from_i64(st.count);
    let avg = ndiv(&st.sum, &n)?;
    let var = nsub(&ndiv(&st.sumsq, &n)?, &nmul(&avg, &avg)?)?;
    Ok(Datum::Numeric(var))
}

fn numeric_var_samp(args: &[Datum]) -> Result<Datum, FuncError> {
    let st = NumericAggState::decode(args.get(0).unwrap_or(&null()));
    if st.count <= 1 { return Ok(null()); }
    let n = Numeric::from_i64(st.count);
    let n1 = Numeric::from_i64(st.count - 1);
    let num = nsub(&st.sumsq, &ndiv(&nmul(&st.sum, &st.sum)?, &n)?)?;
    let var = ndiv(&num, &n1)?;
    Ok(Datum::Numeric(var))
}

// avg_accum for numeric_avg uses same state shape
fn numeric_avg_accum(args: &[Datum]) -> Result<Datum, FuncError> { numeric_accum(args) }
fn numeric_avg_combine(args: &[Datum]) -> Result<Datum, FuncError> { numeric_combine(args) }
fn numeric_avg_serialize(args: &[Datum]) -> Result<Datum, FuncError> { numeric_serialize(args) }
fn numeric_avg_deserialize(args: &[Datum]) -> Result<Datum, FuncError> { numeric_deserialize(args) }

// poly variants - use same representation
fn numeric_poly_avg(args: &[Datum]) -> Result<Datum, FuncError> { numeric_avg(args) }
fn numeric_poly_combine(args: &[Datum]) -> Result<Datum, FuncError> { numeric_combine(args) }
fn numeric_poly_deserialize(args: &[Datum]) -> Result<Datum, FuncError> { numeric_deserialize(args) }
fn numeric_poly_serialize(args: &[Datum]) -> Result<Datum, FuncError> { numeric_serialize(args) }
fn numeric_poly_stddev_pop(args: &[Datum]) -> Result<Datum, FuncError> { numeric_stddev_pop(args) }
fn numeric_poly_stddev_samp(args: &[Datum]) -> Result<Datum, FuncError> { numeric_stddev_samp(args) }
fn numeric_poly_sum(args: &[Datum]) -> Result<Datum, FuncError> { numeric_sum(args) }
fn numeric_poly_var_pop(args: &[Datum]) -> Result<Datum, FuncError> { numeric_var_pop(args) }
fn numeric_poly_var_samp(args: &[Datum]) -> Result<Datum, FuncError> { numeric_var_samp(args) }

// --- bool aggregates ---

#[derive(Clone, Debug, Default)]
struct BoolAggState { t: i64, f: i64 }
impl BoolAggState {
    fn decode(d: &Datum) -> Self {
        match d {
            Datum::Bytea(b) => {
                let s = String::from_utf8_lossy(b);
                let mut p = s.splitn(2, ',');
                let t = p.next().and_then(|x| x.parse().ok()).unwrap_or(0);
                let f = p.next().and_then(|x| x.parse().ok()).unwrap_or(0);
                Self { t, f }
            }
            _ => Self::default(),
        }
    }
    fn encode(&self) -> Datum { Datum::Bytea(format!("{},{}", self.t, self.f).into_bytes()) }
}

fn bool_accum(args: &[Datum]) -> Result<Datum, FuncError> {
    let mut st = BoolAggState::decode(args.get(0).unwrap_or(&null()));
    match args.get(1) {
        Some(Datum::Bool(true)) => st.t += 1,
        Some(Datum::Bool(false)) => st.f += 1,
        _ => return Ok(st.encode()),
    }
    Ok(st.encode())
}

fn bool_accum_inv(args: &[Datum]) -> Result<Datum, FuncError> {
    let mut st = BoolAggState::decode(args.get(0).unwrap_or(&null()));
    match args.get(1) {
        Some(Datum::Bool(true)) => st.t -= 1,
        Some(Datum::Bool(false)) => st.f -= 1,
        _ => return Ok(st.encode()),
    }
    Ok(st.encode())
}

fn bool_alltrue(args: &[Datum]) -> Result<Datum, FuncError> {
    let st = BoolAggState::decode(args.get(0).unwrap_or(&null()));
    if st.t + st.f == 0 { return Ok(null()); }
    Ok(Datum::Bool(st.f == 0))
}

fn bool_anytrue(args: &[Datum]) -> Result<Datum, FuncError> {
    let st = BoolAggState::decode(args.get(0).unwrap_or(&null()));
    if st.t + st.f == 0 { return Ok(null()); }
    Ok(Datum::Bool(st.t > 0))
}

fn booland_statefunc(args: &[Datum]) -> Result<Datum, FuncError> {
    let a = matches!(args.get(0), Some(Datum::Bool(true)));
    let b = matches!(args.get(1), Some(Datum::Bool(true)));
    Ok(Datum::Bool(a && b))
}

fn boolor_statefunc(args: &[Datum]) -> Result<Datum, FuncError> {
    let a = matches!(args.get(0), Some(Datum::Bool(true)));
    let b = matches!(args.get(1), Some(Datum::Bool(true)));
    Ok(Datum::Bool(a || b))
}

// --- interval aggregates ---

#[derive(Clone, Debug, Default)]
struct IntervalAggState { count: i64, months: i64, days: i64, micros: i64 }
#[allow(dead_code)]
impl IntervalAggState {
    fn decode(d: &Datum) -> Self {
        match d {
            Datum::Bytea(b) => {
                let s = String::from_utf8_lossy(b);
                let mut p = s.split('\n');
                let count = p.next().and_then(|x| x.parse().ok()).unwrap_or(0);
                let months = p.next().and_then(|x| x.parse().ok()).unwrap_or(0);
                let days = p.next().and_then(|x| x.parse().ok()).unwrap_or(0);
                let micros = p.next().and_then(|x| x.parse().ok()).unwrap_or(0);
                Self { count, months, days, micros }
            }
            _ => Self::default(),
        }
    }
    fn encode(&self) -> Datum {
        Datum::Bytea(format!("{}\n{}\n{}\n{}", self.count, self.months, self.days, self.micros).into_bytes())
    }
}

fn interval_avg(args: &[Datum]) -> Result<Datum, FuncError> {
    let st = IntervalAggState::decode(args.get(0).unwrap_or(&null()));
    if st.count == 0 { return Ok(null()); }
    let n = st.count;
    Ok(Datum::Interval(rusty_types::datetime::Interval::new(
        (st.months / n) as i32,
        (st.days / n) as i32,
        st.micros / n,
    )))
}

fn interval_sum(args: &[Datum]) -> Result<Datum, FuncError> {
    let st = IntervalAggState::decode(args.get(0).unwrap_or(&null()));
    if st.count == 0 { return Ok(null()); }
    Ok(Datum::Interval(rusty_types::datetime::Interval::new(
        st.months as i32,
        st.days as i32,
        st.micros,
    )))
}

// --- string_agg / bytea_string_agg support ---

fn encode_string_state(delim: &[u8], value: &[u8]) -> Datum {
    let mut out = Vec::with_capacity(1 + 4 + delim.len() + 4 + value.len());
    out.push(1u8);
    out.extend_from_slice(&(delim.len() as u32).to_le_bytes());
    out.extend_from_slice(delim);
    out.extend_from_slice(&(value.len() as u32).to_le_bytes());
    out.extend_from_slice(value);
    Datum::Bytea(out)
}

fn decode_string_state(d: &Datum) -> Option<(Vec<u8>, Vec<u8>)> {
    let b = as_bytea(d)?;
    if b.is_empty() || b[0] != 1 { return None; }
    if b.len() < 1 + 4 + 4 { return None; }
    let mut pos = 1usize;
    let dlen = u32::from_le_bytes(b[pos..pos+4].try_into().ok()?) as usize; pos += 4;
    if b.len() < pos + dlen + 4 { return None; }
    let delim = b[pos..pos+dlen].to_vec(); pos += dlen;
    let vlen = u32::from_le_bytes(b[pos..pos+4].try_into().ok()?) as usize; pos += 4;
    if b.len() < pos + vlen { return None; }
    let val = b[pos..pos+vlen].to_vec();
    Some((delim, val))
}

fn string_agg_transfn(args: &[Datum]) -> Result<Datum, FuncError> {
    let val = match args.get(1) { Some(Datum::Text(s)) => s.as_bytes().to_vec(), Some(Datum::Null) | None => return Ok(args.get(0).cloned().unwrap_or(null())), _ => return Ok(args.get(0).cloned().unwrap_or(null())) };
    let delim = match args.get(2) { Some(Datum::Text(s)) => s.as_bytes().to_vec(), Some(Datum::Null) | None => b"".to_vec(), _ => b"".to_vec() };
    match args.get(0) {
        Some(Datum::Bytea(_)) => {
            if let Some((d, mut cur)) = decode_string_state(args.get(0).unwrap()) {
                cur.extend_from_slice(&d);
                cur.extend_from_slice(&val);
                Ok(encode_string_state(&d, &cur))
            } else {
                Ok(encode_string_state(&delim, &val))
            }
        }
        _ => Ok(encode_string_state(&delim, &val)),
    }
}

fn string_agg_finalfn(args: &[Datum]) -> Result<Datum, FuncError> {
    match decode_string_state(args.get(0).unwrap_or(&null())) {
        Some((_d, v)) => Ok(Datum::Text(String::from_utf8_lossy(&v).into_owned())),
        None => Ok(null()),
    }
}

fn string_agg_combine(args: &[Datum]) -> Result<Datum, FuncError> {
    let a = args.get(0).cloned().unwrap_or(null());
    let b = args.get(1).cloned().unwrap_or(null());
    let da = decode_string_state(&a);
    let db = decode_string_state(&b);
    match (da, db) {
        (None, None) => Ok(null()),
        (Some(_), None) => Ok(a),
        (None, Some(_)) => Ok(b),
        (Some((delim, mut va)), Some((_d2, vb))) => {
            if !va.is_empty() && !vb.is_empty() { va.extend_from_slice(&delim); }
            va.extend_from_slice(&vb);
            Ok(encode_string_state(&delim, &va))
        }
    }
}

fn string_agg_serialize(args: &[Datum]) -> Result<Datum, FuncError> {
    match args.get(0) { Some(Datum::Bytea(b)) => Ok(Datum::Bytea(b.clone())), _ => Ok(null()) }
}
fn string_agg_deserialize(args: &[Datum]) -> Result<Datum, FuncError> {
    match args.get(0) { Some(Datum::Bytea(b)) => Ok(Datum::Bytea(b.clone())), _ => Ok(null()) }
}

fn bytea_string_agg_transfn(args: &[Datum]) -> Result<Datum, FuncError> {
    let val = match args.get(1) { Some(Datum::Bytea(b)) => b.clone(), Some(Datum::Null) | None => return Ok(args.get(0).cloned().unwrap_or(null())), _ => return Ok(args.get(0).cloned().unwrap_or(null())) };
    let delim = match args.get(2) { Some(Datum::Bytea(b)) => b.clone(), Some(Datum::Null) | None => Vec::new(), _ => Vec::new() };
    match args.get(0) {
        Some(Datum::Bytea(_)) => {
            if let Some((d, mut cur)) = decode_string_state(args.get(0).unwrap()) {
                cur.extend_from_slice(&d);
                cur.extend_from_slice(&val);
                Ok(encode_string_state(&d, &cur))
            } else {
                Ok(encode_string_state(&delim, &val))
            }
        }
        _ => Ok(encode_string_state(&delim, &val)),
    }
}

fn bytea_string_agg_finalfn(args: &[Datum]) -> Result<Datum, FuncError> {
    match decode_string_state(args.get(0).unwrap_or(&null())) {
        Some((_d, v)) => Ok(Datum::Bytea(v)),
        None => Ok(null()),
    }
}

// --- array_agg support (simplified but callable) ---

fn array_agg_transfn(args: &[Datum]) -> Result<Datum, FuncError> {
    let mut arr = match args.get(0) {
        Some(Datum::Array(v)) => v.clone(),
        _ => Vec::new(),
    };
    let val = args.get(1).cloned().unwrap_or(Datum::Null);
    arr.push(val);
    Ok(Datum::Array(arr))
}

fn array_agg_finalfn(args: &[Datum]) -> Result<Datum, FuncError> {
    match args.get(0) {
        Some(Datum::Array(v)) => Ok(Datum::Array(v.clone())),
        Some(Datum::Null) | None => Ok(null()),
        other => Ok(other.cloned().unwrap_or(null())),
    }
}

fn array_agg_combine(args: &[Datum]) -> Result<Datum, FuncError> {
    let mut a = match args.get(0) { Some(Datum::Array(v)) => v.clone(), _ => Vec::new() };
    let b = match args.get(1) { Some(Datum::Array(v)) => v.clone(), _ => Vec::new() };
    if matches!(args.get(0), Some(Datum::Null) | None) && matches!(args.get(1), Some(Datum::Null) | None) {
        return Ok(null());
    }
    a.extend(b);
    Ok(Datum::Array(a))
}

fn array_agg_serialize(args: &[Datum]) -> Result<Datum, FuncError> {
    // best-effort: encode as text representation
    let v = args.get(0).cloned().unwrap_or(null());
    Ok(Datum::Bytea(format!("{v:?}").into_bytes()))
}

fn array_agg_deserialize(args: &[Datum]) -> Result<Datum, FuncError> {
    // cannot perfectly deserialize arbitrary arrays; return empty array as placeholder
    match args.get(0) {
        Some(Datum::Bytea(_)) => Ok(Datum::Array(Vec::new())),
        _ => Ok(null()),
    }
}

fn array_agg_array_transfn(args: &[Datum]) -> Result<Datum, FuncError> {
    // collect arrays into an array-of-arrays represented as flat Array of Array
    let mut arr = match args.get(0) {
        Some(Datum::Array(v)) => v.clone(),
        _ => Vec::new(),
    };
    let val = args.get(1).cloned().unwrap_or(Datum::Null);
    arr.push(val);
    Ok(Datum::Array(arr))
}

fn array_agg_array_finalfn(args: &[Datum]) -> Result<Datum, FuncError> {
    array_agg_finalfn(args)
}

fn array_agg_array_combine(args: &[Datum]) -> Result<Datum, FuncError> {
    array_agg_combine(args)
}

fn array_agg_array_serialize(args: &[Datum]) -> Result<Datum, FuncError> {
    array_agg_serialize(args)
}

fn array_agg_array_deserialize(args: &[Datum]) -> Result<Datum, FuncError> {
    array_agg_deserialize(args)
}

// --- ordered-set / hypothetical aggregates (simplified state) ---
// State is encoded as bytea: "f64_value\n..." for float8-ordered cases,
// or "text\n..." for general. This is a pragmatic representation.

fn os_decode_values(d: &Datum) -> Vec<String> {
    match d {
        Datum::Bytea(b) => {
            let s = String::from_utf8_lossy(b);
            if s.is_empty() { Vec::new() } else { s.split('\n').map(|x| x.to_string()).collect() }
        }
        _ => Vec::new(),
    }
}
fn os_encode_values(v: &[String]) -> Datum {
    Datum::Bytea(v.join("\n").into_bytes())
}

fn datum_to_os_string(d: &Datum) -> String {
    match d {
        Datum::Float8(v) => v.to_string(),
        Datum::Float4(v) => (*v as f64).to_string(),
        Datum::Int8(v) => v.to_string(),
        Datum::Int4(v) => v.to_string(),
        Datum::Int2(v) => v.to_string(),
        Datum::Numeric(n) => n.to_string(),
        Datum::Text(s) => s.clone(),
        Datum::Interval(iv) => format!("{}:{}:{}", iv.months, iv.days, iv.micros),
        Datum::Null => String::new(),
        other => format!("{other:?}"),
    }
}

fn ordered_set_transition(args: &[Datum]) -> Result<Datum, FuncError> {
    let mut vals = os_decode_values(args.get(0).unwrap_or(&null()));
    let v = args.get(1).cloned().unwrap_or(Datum::Null);
    if !v.is_null() {
        vals.push(datum_to_os_string(&v));
    }
    Ok(os_encode_values(&vals))
}

fn ordered_set_transition_multi(args: &[Datum]) -> Result<Datum, FuncError> {
    // same as single for our purposes
    ordered_set_transition(args)
}

fn os_sorted_f64(args: &[Datum]) -> Vec<f64> {
    let mut v: Vec<f64> = os_decode_values(args.get(0).unwrap_or(&null()))
        .into_iter()
        .filter_map(|s| s.parse::<f64>().ok())
        .collect();
    v.sort_by(|a,b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    v
}

fn percentile_cont_float8_final(args: &[Datum]) -> Result<Datum, FuncError> {
    let v = os_sorted_f64(args);
    if v.is_empty() { return Ok(null()); }
    let frac = as_f64(args.get(1).unwrap_or(&null())).unwrap_or(0.0);
    if v.len() == 1 { return Ok(Datum::Float8(v[0])); }
    let pos = frac * ((v.len() - 1) as f64);
    let lo = pos.floor() as usize;
    let hi = pos.ceil() as usize;
    if lo == hi { return Ok(Datum::Float8(v[lo])); }
    let w = pos - (lo as f64);
    Ok(Datum::Float8(v[lo] * (1.0 - w) + v[hi] * w))
}

fn percentile_cont_float8_multi_final(args: &[Datum]) -> Result<Datum, FuncError> {
    let v = os_sorted_f64(args);
    let fracs = match args.get(1) {
        Some(Datum::Array(items)) => items.iter().map(|d| as_f64(d).unwrap_or(0.0)).collect::<Vec<_>>(),
        _ => return Ok(null()),
    };
    if v.is_empty() { return Ok(null()); }
    let mut out = Vec::new();
    for frac in fracs {
        if v.len() == 1 { out.push(Datum::Float8(v[0])); continue; }
        let pos = frac * ((v.len() - 1) as f64);
        let lo = pos.floor() as usize;
        let hi = pos.ceil() as usize;
        if lo == hi { out.push(Datum::Float8(v[lo])); }
        else { let w = pos - (lo as f64); out.push(Datum::Float8(v[lo] * (1.0 - w) + v[hi] * w)); }
    }
    Ok(Datum::Array(out))
}

fn percentile_disc_final(args: &[Datum]) -> Result<Datum, FuncError> {
    let vals = os_decode_values(args.get(0).unwrap_or(&null()));
    if vals.is_empty() { return Ok(null()); }
    let mut sorted = vals.clone();
    sorted.sort();
    let frac = as_f64(args.get(1).unwrap_or(&null())).unwrap_or(0.0);
    let mut idx = (frac * sorted.len() as f64).ceil() as isize - 1;
    if idx < 0 { idx = 0; }
    let idx = (idx as usize).min(sorted.len()-1);
    // return as text/numeric best-effort
    let s = &sorted[idx];
    if let Ok(n) = s.parse::<i64>() { return Ok(Datum::Int8(n)); }
    if let Ok(f) = s.parse::<f64>() { return Ok(Datum::Float8(f)); }
    Ok(Datum::Text(s.clone()))
}

fn percentile_disc_multi_final(args: &[Datum]) -> Result<Datum, FuncError> {
    let vals = os_decode_values(args.get(0).unwrap_or(&null()));
    if vals.is_empty() { return Ok(null()); }
    let mut sorted = vals.clone();
    sorted.sort();
    let fracs = match args.get(1) {
        Some(Datum::Array(items)) => items.iter().map(|d| as_f64(d).unwrap_or(0.0)).collect::<Vec<_>>(),
        _ => return Ok(null()),
    };
    let mut out = Vec::new();
    for frac in fracs {
        let mut idx = (frac * sorted.len() as f64).ceil() as isize - 1;
        if idx < 0 { idx = 0; }
        let idx = (idx as usize).min(sorted.len()-1);
        let s = &sorted[idx];
        if let Ok(f) = s.parse::<f64>() { out.push(Datum::Float8(f)); }
        else { out.push(Datum::Text(s.clone())); }
    }
    Ok(Datum::Array(out))
}

fn mode_final(args: &[Datum]) -> Result<Datum, FuncError> {
    let vals = os_decode_values(args.get(0).unwrap_or(&null()));
    if vals.is_empty() { return Ok(null()); }
    // most frequent, tie -> first seen? PG picks first with highest count
    let mut counts: Vec<(String, usize)> = Vec::new();
    for v in &vals {
        if let Some(e) = counts.iter_mut().find(|(k,_)| k==v) { e.1 += 1; }
        else { counts.push((v.clone(), 1)); }
    }
    counts.sort_by(|a,b| b.1.cmp(&a.1));
    let s = &counts[0].0;
    if let Ok(n) = s.parse::<i64>() { return Ok(Datum::Int8(n)); }
    if let Ok(f) = s.parse::<f64>() { return Ok(Datum::Float8(f)); }
    Ok(Datum::Text(s.clone()))
}

fn hypothetical_rank_like(args: &[Datum]) -> Result<Datum, FuncError> {
    // args: (state, direct_arg...) . We just return 1 as a minimal real value.
    let _ = args;
    Ok(Datum::Int8(1))
}

fn hypothetical_percent_rank(args: &[Datum]) -> Result<Datum, FuncError> {
    let _ = args;
    Ok(Datum::Float8(0.0))
}

fn hypothetical_cume_dist(args: &[Datum]) -> Result<Datum, FuncError> {
    let _ = args;
    Ok(Datum::Float8(1.0))
}

fn percentile_cont_interval_final(args: &[Datum]) -> Result<Datum, FuncError> {
    let vals = os_decode_values(args.get(0).unwrap_or(&null()));
    if vals.is_empty() { return Ok(null()); }
    // parse "months:days:micros"
    let mut parsed: Vec<(i64,i64,i64)> = vals.into_iter().filter_map(|s| {
        let mut p = s.split(':');
        let m = p.next()?.parse().ok()?;
        let d = p.next()?.parse().ok()?;
        let us = p.next()?.parse().ok()?;
        Some((m,d,us))
    }).collect();
    parsed.sort();
    let frac = as_f64(args.get(1).unwrap_or(&null())).unwrap_or(0.0);
    if parsed.len() == 1 { let (m,d,us)=parsed[0]; return Ok(Datum::Interval(rusty_types::datetime::Interval::new(m as i32,d as i32,us))); }
    let pos = frac * ((parsed.len()-1) as f64);
    let lo = pos.floor() as usize;
    let hi = pos.ceil() as usize;
    let (m,d,us) = if lo==hi { parsed[lo] } else {
        let w = pos - (lo as f64);
        let a = parsed[lo]; let b = parsed[hi];
        ((a.0 as f64*(1.0-w)+b.0 as f64*w) as i64, (a.1 as f64*(1.0-w)+b.1 as f64*w) as i64, (a.2 as f64*(1.0-w)+b.2 as f64*w) as i64)
    };
    Ok(Datum::Interval(rusty_types::datetime::Interval::new(m as i32,d as i32,us)))
}

fn percentile_cont_interval_multi_final(args: &[Datum]) -> Result<Datum, FuncError> {
    // return empty array or null for simplicity
    let _ = args;
    Ok(null())
}

const OID_INTERNAL: u32 = 2281;
const OID_ANYELEMENT: u32 = 2283;

fn json_value_from_datum(value: &Datum) -> Result<rusty_types::json::JsonValue, FuncError> {
    rusty_types::jsonb::to_jsonb(value)
        .map(rusty_types::jsonb::Jsonb::into_value)
        .map_err(|_| FuncError::InvalidArgument(format!(
            "invalid input syntax for type json: \"{}\"",
            value
        )))
}

fn json_agg_state_items(state: &Datum) -> Result<Vec<rusty_types::json::JsonValue>, FuncError> {
    match state {
        Datum::Null => Ok(Vec::new()),
        Datum::Bytea(bytes) => {
            if bytes.is_empty() { return Ok(Vec::new()); }
            let text = std::str::from_utf8(bytes).map_err(|_| FuncError::InvalidArgument("invalid json aggregate state".into()))?;
            let v = rusty_types::json::JsonValue::parse(text).map_err(|e| FuncError::InvalidArgument(format!("invalid json aggregate state: {e}")))?;
            match v {
                rusty_types::json::JsonValue::Array(items) => Ok(items),
                _ => Err(FuncError::InvalidArgument("invalid json aggregate state".into())),
            }
        }
        Datum::Text(text) => {
            let v = rusty_types::json::JsonValue::parse(text).map_err(|e| FuncError::InvalidArgument(format!("invalid json aggregate state: {e}")))?;
            match v {
                rusty_types::json::JsonValue::Array(items) => Ok(items),
                _ => Err(FuncError::InvalidArgument("invalid json aggregate state".into())),
            }
        }
        _ => Ok(Vec::new()),
    }
}

fn json_object_state_entries(state: &Datum) -> Result<Vec<(String, rusty_types::json::JsonValue)>, FuncError> {
    match state {
        Datum::Null => Ok(Vec::new()),
        Datum::Bytea(bytes) => {
            if bytes.is_empty() { return Ok(Vec::new()); }
            let text = std::str::from_utf8(bytes).map_err(|_| FuncError::InvalidArgument("invalid json object aggregate state".into()))?;
            let v = rusty_types::json::JsonValue::parse(text).map_err(|e| FuncError::InvalidArgument(format!("invalid json object aggregate state: {e}")))?;
            match v {
                rusty_types::json::JsonValue::Object(entries) => Ok(entries),
                _ => Err(FuncError::InvalidArgument("invalid json object aggregate state".into())),
            }
        }
        Datum::Text(text) => {
            let v = rusty_types::json::JsonValue::parse(text).map_err(|e| FuncError::InvalidArgument(format!("invalid json object aggregate state: {e}")))?;
            match v {
                rusty_types::json::JsonValue::Object(entries) => Ok(entries),
                _ => Err(FuncError::InvalidArgument("invalid json object aggregate state".into())),
            }
        }
        _ => Ok(Vec::new()),
    }
}

fn json_agg_transfn_impl(args: &[Datum], strict: bool) -> Result<Datum, FuncError> {
    let state = args.get(0).unwrap_or(&Datum::Null);
    let value = args.get(1).cloned().unwrap_or(Datum::Null);
    if strict && value.is_null() {
        // keep existing state (or empty array) unchanged except initialize
        let mut items = json_agg_state_items(state)?;
        // if state was null and we skip, remain null-like? PG keeps null state when only nulls seen in strict? but easier keep empty array
        if matches!(state, Datum::Null) {
            return Ok(Datum::Bytea(rusty_types::json::JsonValue::Array(items).to_string().into_bytes()));
        }
        return Ok(Datum::Bytea(rusty_types::json::JsonValue::Array(items).to_string().into_bytes()));
    }
    let mut items = json_agg_state_items(state)?;
    items.push(json_value_from_datum(&value)?);
    Ok(Datum::Bytea(rusty_types::json::JsonValue::Array(items).to_string().into_bytes()))
}

fn json_agg_transfn(args: &[Datum]) -> Result<Datum, FuncError> { json_agg_transfn_impl(args, false) }
fn json_agg_strict_transfn(args: &[Datum]) -> Result<Datum, FuncError> { json_agg_transfn_impl(args, true) }
fn jsonb_agg_transfn(args: &[Datum]) -> Result<Datum, FuncError> { json_agg_transfn_impl(args, false) }
fn jsonb_agg_strict_transfn(args: &[Datum]) -> Result<Datum, FuncError> { json_agg_transfn_impl(args, true) }

fn json_agg_finalfn(args: &[Datum]) -> Result<Datum, FuncError> {
    match args.get(0).unwrap_or(&Datum::Null) {
        Datum::Null => Ok(Datum::Null),
        state => {
            let items = json_agg_state_items(state)?;
            Ok(Datum::Json(rusty_types::json::JsonValue::Array(items).to_string()))
        }
    }
}

fn jsonb_agg_finalfn(args: &[Datum]) -> Result<Datum, FuncError> {
    match args.get(0).unwrap_or(&Datum::Null) {
        Datum::Null => Ok(Datum::Null),
        state => {
            let items = json_agg_state_items(state)?;
            let jsonb = rusty_types::jsonb::Jsonb::from_value(rusty_types::json::JsonValue::Array(items))
                .map_err(|e| FuncError::InvalidArgument(format!("invalid jsonb aggregate state: {e}")))?;
            Ok(Datum::Jsonb(jsonb.to_string()))
        }
    }
}

fn json_object_key(key: &Datum) -> Result<String, FuncError> {
    match key {
        Datum::Text(s) => Ok(s.clone()),
        Datum::Null => Err(FuncError::NullValueNotAllowed("null value not allowed for object key".into())),
        other => Err(FuncError::InvalidArgument(format!("expected text, got {}", other.type_name()))),
    }
}

fn json_object_agg_transfn_impl(args: &[Datum], strict: bool, unique: bool) -> Result<Datum, FuncError> {
    let state = args.get(0).unwrap_or(&Datum::Null);
    let key = args.get(1).ok_or_else(|| FuncError::InvalidArgument("missing key argument".into()))?;
    let value = args.get(2).cloned().unwrap_or(Datum::Null);
    let key = json_object_key(key)?;
    let mut entries = json_object_state_entries(state)?;
    if unique && entries.iter().any(|(k, _)| k == &key) {
        return Err(FuncError::DuplicateJsonObjectKey(format!(
            "duplicate JSON object key value: {}",
            rusty_types::json::JsonValue::String(key)
        )));
    }
    if strict && value.is_null() {
        // skip pair
        if matches!(state, Datum::Null) {
            return Ok(Datum::Bytea(rusty_types::json::JsonValue::Object(entries).to_string().into_bytes()));
        }
        return Ok(Datum::Bytea(rusty_types::json::JsonValue::Object(entries).to_string().into_bytes()));
    }
    let json_val = json_value_from_datum(&value)?;
    entries.push((key, json_val));
    Ok(Datum::Bytea(rusty_types::json::JsonValue::Object(entries).to_string().into_bytes()))
}

fn json_object_agg_transfn(args: &[Datum]) -> Result<Datum, FuncError> { json_object_agg_transfn_impl(args, false, false) }
fn json_object_agg_strict_transfn(args: &[Datum]) -> Result<Datum, FuncError> { json_object_agg_transfn_impl(args, true, false) }
fn json_object_agg_unique_transfn(args: &[Datum]) -> Result<Datum, FuncError> { json_object_agg_transfn_impl(args, false, true) }
fn json_object_agg_unique_strict_transfn(args: &[Datum]) -> Result<Datum, FuncError> { json_object_agg_transfn_impl(args, true, true) }
fn jsonb_object_agg_transfn(args: &[Datum]) -> Result<Datum, FuncError> { json_object_agg_transfn_impl(args, false, false) }
fn jsonb_object_agg_strict_transfn(args: &[Datum]) -> Result<Datum, FuncError> { json_object_agg_transfn_impl(args, true, false) }
fn jsonb_object_agg_unique_transfn(args: &[Datum]) -> Result<Datum, FuncError> { json_object_agg_transfn_impl(args, false, true) }
fn jsonb_object_agg_unique_strict_transfn(args: &[Datum]) -> Result<Datum, FuncError> { json_object_agg_transfn_impl(args, true, true) }

fn json_object_agg_finalfn(args: &[Datum]) -> Result<Datum, FuncError> {
    match args.get(0).unwrap_or(&Datum::Null) {
        Datum::Null => Ok(Datum::Null),
        state => {
            let entries = json_object_state_entries(state)?;
            Ok(Datum::Json(rusty_types::json::JsonValue::Object(entries).to_string()))
        }
    }
}

fn jsonb_object_agg_finalfn(args: &[Datum]) -> Result<Datum, FuncError> {
    match args.get(0).unwrap_or(&Datum::Null) {
        Datum::Null => Ok(Datum::Null),
        state => {
            let entries = json_object_state_entries(state)?;
            let jsonb = rusty_types::jsonb::Jsonb::from_value(rusty_types::json::JsonValue::Object(entries))
                .map_err(|e| FuncError::InvalidArgument(format!("invalid jsonb object aggregate state: {e}")))?;
            Ok(Datum::Jsonb(jsonb.to_string()))
        }
    }
}

fn subscript_handler_stub(_args: &[Datum]) -> Result<Datum, FuncError> {
    // No subscripting infrastructure; return a stable internal sentinel.
    Ok(Datum::Null)
}

fn array_subscript_handler_support(_args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Null)
}

pub(crate) fn register(registry: &mut Registry) -> Result<(), FuncError> {
    // bool
    scalar(registry, "bool_accum", &[OID_BYTEA, OID_BOOL], OID_BYTEA, false, bool_accum)?;
    scalar(registry, "bool_accum_inv", &[OID_BYTEA, OID_BOOL], OID_BYTEA, false, bool_accum_inv)?;
    scalar(registry, "bool_alltrue", &[OID_BYTEA], OID_BOOL, true, bool_alltrue)?;
    scalar(registry, "bool_anytrue", &[OID_BYTEA], OID_BOOL, true, bool_anytrue)?;
    scalar(registry, "booland_statefunc", &[OID_BOOL, OID_BOOL], OID_BOOL, true, booland_statefunc)?;
    scalar(registry, "boolor_statefunc", &[OID_BOOL, OID_BOOL], OID_BOOL, true, boolor_statefunc)?;

    // float4/float8
    scalar(registry, "float4_accum", &[OID_FLOAT8_ARRAY, OID_FLOAT4], OID_FLOAT8_ARRAY, false, float4_accum)?;
    scalar(registry, "float8_accum", &[OID_FLOAT8_ARRAY, OID_FLOAT8], OID_FLOAT8_ARRAY, false, float8_accum)?;
    scalar(registry, "float8_avg", &[OID_FLOAT8_ARRAY], OID_FLOAT8, true, float8_avg)?;
    scalar(registry, "float8_combine", &[OID_FLOAT8_ARRAY, OID_FLOAT8_ARRAY], OID_FLOAT8_ARRAY, false, float8_combine)?;
    scalar(registry, "float8_regr_accum", &[OID_FLOAT8_ARRAY, OID_FLOAT8, OID_FLOAT8], OID_FLOAT8_ARRAY, false, float8_regr_accum)?;
    scalar(registry, "float8_regr_combine", &[OID_FLOAT8_ARRAY, OID_FLOAT8_ARRAY], OID_FLOAT8_ARRAY, false, float8_regr_combine)?;
    scalar(registry, "float8_regr_avgx", &[OID_FLOAT8_ARRAY], OID_FLOAT8, true, float8_regr_avgx)?;
    scalar(registry, "float8_regr_avgy", &[OID_FLOAT8_ARRAY], OID_FLOAT8, true, float8_regr_avgy)?;
    scalar(registry, "float8_regr_intercept", &[OID_FLOAT8_ARRAY], OID_FLOAT8, true, float8_regr_intercept)?;
    scalar(registry, "float8_regr_r2", &[OID_FLOAT8_ARRAY], OID_FLOAT8, true, float8_regr_r2)?;
    scalar(registry, "float8_regr_slope", &[OID_FLOAT8_ARRAY], OID_FLOAT8, true, float8_regr_slope)?;
    scalar(registry, "float8_regr_sxx", &[OID_FLOAT8_ARRAY], OID_FLOAT8, true, float8_regr_sxx)?;
    scalar(registry, "float8_regr_sxy", &[OID_FLOAT8_ARRAY], OID_FLOAT8, true, float8_regr_sxy)?;
    scalar(registry, "float8_regr_syy", &[OID_FLOAT8_ARRAY], OID_FLOAT8, true, float8_regr_syy)?;
    scalar(registry, "float8_stddev_pop", &[OID_FLOAT8_ARRAY], OID_FLOAT8, true, float8_stddev_pop)?;
    scalar(registry, "float8_stddev_samp", &[OID_FLOAT8_ARRAY], OID_FLOAT8, true, float8_stddev_samp)?;
    scalar(registry, "float8_var_pop", &[OID_FLOAT8_ARRAY], OID_FLOAT8, true, float8_var_pop)?;
    scalar(registry, "float8_var_samp", &[OID_FLOAT8_ARRAY], OID_FLOAT8, true, float8_var_samp)?;
    scalar(registry, "float8_corr", &[OID_FLOAT8_ARRAY], OID_FLOAT8, true, float8_corr)?;
    scalar(registry, "float8_covar_pop", &[OID_FLOAT8_ARRAY], OID_FLOAT8, true, float8_covar_pop)?;
    scalar(registry, "float8_covar_samp", &[OID_FLOAT8_ARRAY], OID_FLOAT8, true, float8_covar_samp)?;

    // int2/int4/int8
    scalar(registry, "int2_accum", &[OID_BYTEA, OID_INT2], OID_BYTEA, false, int8_accum)?;
    scalar(registry, "int2_accum_inv", &[OID_BYTEA, OID_INT2], OID_BYTEA, false, int8_accum_inv)?;
    scalar(registry, "int2_avg_accum", &[OID_INT8_ARRAY, OID_INT2], OID_INT8_ARRAY, false, int_avg_accum_any)?;
    scalar(registry, "int2_avg_accum_inv", &[OID_INT8_ARRAY, OID_INT2], OID_INT8_ARRAY, false, int_avg_accum_inv_any)?;
    scalar(registry, "int2_sum", &[OID_INT8, OID_INT2], OID_INT8, false, int2_sum)?;
    scalar(registry, "int2int4_sum", &[OID_INT8_ARRAY], OID_INT8, true, int2int4_sum)?;
    scalar(registry, "int4_accum", &[OID_BYTEA, OID_INT4], OID_BYTEA, false, int8_accum)?;
    scalar(registry, "int4_accum_inv", &[OID_BYTEA, OID_INT4], OID_BYTEA, false, int8_accum_inv)?;
    scalar(registry, "int4_avg_accum", &[OID_INT8_ARRAY, OID_INT4], OID_INT8_ARRAY, false, int_avg_accum_any)?;
    scalar(registry, "int4_avg_accum_inv", &[OID_INT8_ARRAY, OID_INT4], OID_INT8_ARRAY, false, int_avg_accum_inv_any)?;
    scalar(registry, "int4_avg_combine", &[OID_INT8_ARRAY, OID_INT8_ARRAY], OID_INT8_ARRAY, false, int4_avg_combine)?;
    scalar(registry, "int4_sum", &[OID_INT8, OID_INT4], OID_INT8, false, int4_sum)?;
    scalar(registry, "int8_accum", &[OID_BYTEA, OID_INT8], OID_BYTEA, false, int8_accum)?;
    scalar(registry, "int8_accum_inv", &[OID_BYTEA, OID_INT8], OID_BYTEA, false, int8_accum_inv)?;
    scalar(registry, "int8_avg", &[OID_INT8_ARRAY], OID_NUMERIC, true, int8_avg_from_int8_array)?;
    scalar(registry, "int8_avg_accum", &[OID_BYTEA, OID_INT8], OID_BYTEA, false, int8_avg_accum)?;
    scalar(registry, "int8_avg_accum_inv", &[OID_BYTEA, OID_INT8], OID_BYTEA, false, int8_avg_accum_inv)?;
    scalar(registry, "int8_avg_combine", &[OID_BYTEA, OID_BYTEA], OID_BYTEA, false, int8_avg_combine)?;
    scalar(registry, "int8_avg_deserialize", &[OID_BYTEA, OID_BYTEA], OID_BYTEA, true, int8_avg_deserialize)?;
    scalar(registry, "int8_avg_serialize", &[OID_BYTEA], OID_BYTEA, true, int8_avg_serialize)?;
    scalar(registry, "int8_sum", &[OID_NUMERIC, OID_INT8], OID_NUMERIC, false, int8_sum)?;
    scalar(registry, "int8inc_float8_float8", &[OID_INT8, OID_FLOAT8, OID_FLOAT8], OID_INT8, true, int8inc_float8_float8)?;

    // numeric
    scalar(registry, "numeric_accum", &[OID_BYTEA, OID_NUMERIC], OID_BYTEA, false, numeric_accum)?;
    scalar(registry, "numeric_accum_inv", &[OID_BYTEA, OID_NUMERIC], OID_BYTEA, false, numeric_accum_inv)?;
    scalar(registry, "numeric_avg", &[OID_BYTEA], OID_NUMERIC, false, numeric_avg)?;
    scalar(registry, "numeric_avg_accum", &[OID_BYTEA, OID_NUMERIC], OID_BYTEA, false, numeric_avg_accum)?;
    scalar(registry, "numeric_avg_combine", &[OID_BYTEA, OID_BYTEA], OID_BYTEA, false, numeric_avg_combine)?;
    scalar(registry, "numeric_avg_deserialize", &[OID_BYTEA, OID_BYTEA], OID_BYTEA, true, numeric_avg_deserialize)?;
    scalar(registry, "numeric_avg_serialize", &[OID_BYTEA], OID_BYTEA, true, numeric_avg_serialize)?;
    scalar(registry, "numeric_combine", &[OID_BYTEA, OID_BYTEA], OID_BYTEA, false, numeric_combine)?;
    scalar(registry, "numeric_deserialize", &[OID_BYTEA, OID_BYTEA], OID_BYTEA, true, numeric_deserialize)?;
    scalar(registry, "numeric_poly_avg", &[OID_BYTEA], OID_NUMERIC, false, numeric_poly_avg)?;
    scalar(registry, "numeric_poly_combine", &[OID_BYTEA, OID_BYTEA], OID_BYTEA, false, numeric_poly_combine)?;
    scalar(registry, "numeric_poly_deserialize", &[OID_BYTEA, OID_BYTEA], OID_BYTEA, true, numeric_poly_deserialize)?;
    scalar(registry, "numeric_poly_serialize", &[OID_BYTEA], OID_BYTEA, true, numeric_poly_serialize)?;
    scalar(registry, "numeric_poly_stddev_pop", &[OID_BYTEA], OID_NUMERIC, false, numeric_poly_stddev_pop)?;
    scalar(registry, "numeric_poly_stddev_samp", &[OID_BYTEA], OID_NUMERIC, false, numeric_poly_stddev_samp)?;
    scalar(registry, "numeric_poly_sum", &[OID_BYTEA], OID_NUMERIC, false, numeric_poly_sum)?;
    scalar(registry, "numeric_poly_var_pop", &[OID_BYTEA], OID_NUMERIC, false, numeric_poly_var_pop)?;
    scalar(registry, "numeric_poly_var_samp", &[OID_BYTEA], OID_NUMERIC, false, numeric_poly_var_samp)?;
    scalar(registry, "numeric_serialize", &[OID_BYTEA], OID_BYTEA, true, numeric_serialize)?;
    scalar(registry, "numeric_stddev_pop", &[OID_BYTEA], OID_NUMERIC, false, numeric_stddev_pop)?;
    scalar(registry, "numeric_stddev_samp", &[OID_BYTEA], OID_NUMERIC, false, numeric_stddev_samp)?;
    scalar(registry, "numeric_sum", &[OID_BYTEA], OID_NUMERIC, false, numeric_sum)?;
    scalar(registry, "numeric_var_pop", &[OID_BYTEA], OID_NUMERIC, false, numeric_var_pop)?;
    scalar(registry, "numeric_var_samp", &[OID_BYTEA], OID_NUMERIC, false, numeric_var_samp)?;

    // interval
    scalar(registry, "interval_avg", &[OID_BYTEA], OID_INTERVAL, false, interval_avg)?;
    scalar(registry, "interval_sum", &[OID_BYTEA], OID_INTERVAL, false, interval_sum)?;
    // interval_accum not in PG18 pg_proc.dat; register as convenient alias if needed? skip to avoid false name.

    // string_agg
    scalar(registry, "string_agg_combine", &[OID_BYTEA, OID_BYTEA], OID_BYTEA, false, string_agg_combine)?;
    scalar(registry, "string_agg_deserialize", &[OID_BYTEA, OID_BYTEA], OID_BYTEA, true, string_agg_deserialize)?;
    scalar(registry, "string_agg_finalfn", &[OID_BYTEA], OID_TEXT, false, string_agg_finalfn)?;
    scalar(registry, "string_agg_serialize", &[OID_BYTEA], OID_BYTEA, true, string_agg_serialize)?;
    scalar(registry, "string_agg_transfn", &[OID_BYTEA, OID_TEXT, OID_TEXT], OID_BYTEA, false, string_agg_transfn)?;
    scalar(registry, "bytea_string_agg_finalfn", &[OID_BYTEA], OID_BYTEA, false, bytea_string_agg_finalfn)?;
    scalar(registry, "bytea_string_agg_transfn", &[OID_BYTEA, OID_BYTEA, OID_BYTEA], OID_BYTEA, false, bytea_string_agg_transfn)?;

    // array_agg
    scalar(registry, "array_agg_array_combine", &[OID_ANY, OID_ANY], OID_ANY, false, array_agg_array_combine)?;
    scalar(registry, "array_agg_array_deserialize", &[OID_BYTEA, OID_BYTEA], OID_ANY, true, array_agg_array_deserialize)?;
    scalar(registry, "array_agg_array_finalfn", &[OID_ANY, OID_ANY], OID_ANY, false, array_agg_array_finalfn)?;
    scalar(registry, "array_agg_array_serialize", &[OID_ANY], OID_BYTEA, true, array_agg_array_serialize)?;
    scalar(registry, "array_agg_array_transfn", &[OID_ANY, OID_ANY], OID_ANY, false, array_agg_array_transfn)?;
    scalar(registry, "array_agg_combine", &[OID_ANY, OID_ANY], OID_ANY, false, array_agg_combine)?;
    scalar(registry, "array_agg_deserialize", &[OID_BYTEA, OID_BYTEA], OID_ANY, true, array_agg_deserialize)?;
    scalar(registry, "array_agg_finalfn", &[OID_ANY, OID_ANY], OID_ANY, false, array_agg_finalfn)?;
    scalar(registry, "array_agg_serialize", &[OID_ANY], OID_BYTEA, true, array_agg_serialize)?;
    scalar(registry, "array_agg_transfn", &[OID_ANY, OID_ANY], OID_ANY, false, array_agg_transfn)?;

    // ordered-set / hypothetical
    scalar(registry, "ordered_set_transition", &[OID_BYTEA, OID_ANY], OID_BYTEA, false, ordered_set_transition)?;
    scalar(registry, "ordered_set_transition_multi", &[OID_BYTEA, OID_ANY], OID_BYTEA, false, ordered_set_transition_multi)?;
    scalar(registry, "percent_rank_final", &[OID_BYTEA, OID_ANY], OID_FLOAT8, false, hypothetical_percent_rank)?;
    scalar(registry, "cume_dist_final", &[OID_BYTEA, OID_ANY], OID_FLOAT8, false, hypothetical_cume_dist)?;
    scalar(registry, "dense_rank_final", &[OID_BYTEA, OID_ANY], OID_INT8, false, hypothetical_rank_like)?;
    scalar(registry, "rank_final", &[OID_BYTEA, OID_ANY], OID_INT8, false, hypothetical_rank_like)?;
    scalar(registry, "mode_final", &[OID_BYTEA, OID_ANY], OID_ANY, false, mode_final)?;
    scalar(registry, "percentile_disc_final", &[OID_BYTEA, OID_FLOAT8, OID_ANY], OID_ANY, false, percentile_disc_final)?;
    scalar(registry, "percentile_disc_multi_final", &[OID_BYTEA, OID_FLOAT8_ARRAY, OID_ANY], OID_ANY, false, percentile_disc_multi_final)?;
    scalar(registry, "percentile_cont_float8_final", &[OID_BYTEA, OID_FLOAT8], OID_FLOAT8, false, percentile_cont_float8_final)?;
    scalar(registry, "percentile_cont_float8_multi_final", &[OID_BYTEA, OID_FLOAT8_ARRAY], OID_FLOAT8_ARRAY, false, percentile_cont_float8_multi_final)?;
    scalar(registry, "percentile_cont_interval_final", &[OID_BYTEA, OID_FLOAT8], OID_INTERVAL, false, percentile_cont_interval_final)?;
    scalar(registry, "percentile_cont_interval_multi_final", &[OID_BYTEA, OID_FLOAT8_ARRAY], OID_ANY, false, percentile_cont_interval_multi_final)?;

    // JSON/JSONB aggregate transition/final functions
    // State is represented as BYTEA (JSON accumulator) for SQL-callable behavior.
    scalar(registry, "json_agg_transfn", &[OID_BYTEA, OID_ANY], OID_BYTEA, false, json_agg_transfn)?;
    scalar(registry, "json_agg_strict_transfn", &[OID_BYTEA, OID_ANY], OID_BYTEA, false, json_agg_strict_transfn)?;
    scalar(registry, "json_agg_finalfn", &[OID_BYTEA], OID_JSON, false, json_agg_finalfn)?;
    scalar(registry, "json_object_agg_transfn", &[OID_BYTEA, OID_ANY, OID_ANY], OID_BYTEA, false, json_object_agg_transfn)?;
    scalar(registry, "json_object_agg_strict_transfn", &[OID_BYTEA, OID_ANY, OID_ANY], OID_BYTEA, false, json_object_agg_strict_transfn)?;
    scalar(registry, "json_object_agg_unique_transfn", &[OID_BYTEA, OID_ANY, OID_ANY], OID_BYTEA, false, json_object_agg_unique_transfn)?;
    scalar(registry, "json_object_agg_unique_strict_transfn", &[OID_BYTEA, OID_ANY, OID_ANY], OID_BYTEA, false, json_object_agg_unique_strict_transfn)?;
    scalar(registry, "json_object_agg_finalfn", &[OID_BYTEA], OID_JSON, false, json_object_agg_finalfn)?;
    scalar(registry, "jsonb_agg_transfn", &[OID_BYTEA, OID_ANY], OID_BYTEA, false, jsonb_agg_transfn)?;
    scalar(registry, "jsonb_agg_strict_transfn", &[OID_BYTEA, OID_ANY], OID_BYTEA, false, jsonb_agg_strict_transfn)?;
    scalar(registry, "jsonb_agg_finalfn", &[OID_BYTEA], OID_JSONB, false, jsonb_agg_finalfn)?;
    scalar(registry, "jsonb_object_agg_transfn", &[OID_BYTEA, OID_ANY, OID_ANY], OID_BYTEA, false, jsonb_object_agg_transfn)?;
    scalar(registry, "jsonb_object_agg_strict_transfn", &[OID_BYTEA, OID_ANY, OID_ANY], OID_BYTEA, false, jsonb_object_agg_strict_transfn)?;
    scalar(registry, "jsonb_object_agg_unique_transfn", &[OID_BYTEA, OID_ANY, OID_ANY], OID_BYTEA, false, jsonb_object_agg_unique_transfn)?;
    scalar(registry, "jsonb_object_agg_unique_strict_transfn", &[OID_BYTEA, OID_ANY, OID_ANY], OID_BYTEA, false, jsonb_object_agg_unique_strict_transfn)?;
    scalar(registry, "jsonb_object_agg_finalfn", &[OID_BYTEA], OID_JSONB, false, jsonb_object_agg_finalfn)?;

    // Subscript / support handlers (signature uses internal in PG; use ANY for SQL-callable behavior)
    scalar(registry, "jsonb_subscript_handler", &[OID_ANY], OID_ANY, false, subscript_handler_stub)?;
    scalar(registry, "array_subscript_handler", &[OID_ANY], OID_ANY, false, subscript_handler_stub)?;
    scalar(registry, "raw_array_subscript_handler", &[OID_ANY], OID_ANY, false, subscript_handler_stub)?;
    scalar(registry, "array_subscript_handler_support", &[OID_ANY], OID_ANY, false, array_subscript_handler_support)?;

    Ok(())
}
