//! `generate_series`, one value at a time. A query that reads only the
//! series, or stops early, never holds all of it.
use super::*;
use scalar::bad;
use Value::{Int4, Int8, Number, Temporal};

pub struct Series {
    /// What comes next, unless the series has ended.
    next: Option<Value>,
    end: Value,
    step: Value,
    /// How a value compares with `end` once it is past it.
    past: Ordering,
}

impl Series {
    /// `args` are the first value, the last one and maybe the step, all of
    /// one type; none is NULL.
    pub fn new(args: &[Value]) -> Result<Series, SqlError> {
        let first = args.first().ok_or_else(bad)?.clone();
        let end = args.get(1).ok_or_else(bad)?.clone();
        let step = match args.get(2) {
            Some(v) => v.clone(),
            None => match first { Int4(_) => Int4(1), Int8(_) => Int8(1), _ => Number(types::Numeric::from_i64(1)) },
        };
        let zero = if matches!(step, Temporal(_)) { types::parse_text(Type::Interval, "0 seconds")? } else { Int4(0) };
        let past = types::compare(&step, &zero)?.ok_or_else(bad)?;
        if past == Ordering::Equal {
            return Err(SqlError::new("22023", "step size cannot equal zero".to_string()));
        }
        let mut series = Series { next: None, end, step, past };
        if !series.ended(&first)? { series.next = Some(first); }
        Ok(series)
    }

    fn ended(&self, x: &Value) -> Result<bool, SqlError> {
        Ok(match (x, &self.end) {
            (Int4(a), Int4(b)) => a.cmp(b) == self.past,
            (Int8(a), Int8(b)) => a.cmp(b) == self.past,
            _ => types::compare(x, &self.end)? == Some(self.past),
        })
    }

    pub fn next(&mut self, db: &Engine) -> Result<Option<Value>, SqlError> {
        let Some(x) = self.next.take() else { return Ok(None); };
        if x == self.end { return Ok(Some(x)); }
        let after = match (&x, &self.step) {
            (Int4(t), Int4(d)) => t.checked_add(*d).map(Int4),
            (Int8(t), Int8(d)) => t.checked_add(*d).map(Int8),
            (Temporal(t), Temporal(d)) => Some(Temporal(t.add(*d, db.settings.zone)?)),
            _ => Some(types::arithmetic(types::ArithmeticOp::Add, &x, &self.step)?),
        };
        if let Some(after) = after {
            if types::compare(&after, &x)? != Some(self.past) { return Err(bad()); }
            if !self.ended(&after)? { self.next = Some(after); }
        }
        Ok(Some(x))
    }
}

/// The rows of one set-returning function of a select list.
pub enum Rows {
    Made(std::vec::IntoIter<Row>),
    Series(Series),
}

impl Rows {
    /// The next row's only column.
    pub fn next(&mut self, db: &Engine) -> Result<Option<Value>, SqlError> {
        match self {
            Rows::Made(rows) => Ok(rows.next().map(|r| r.into_iter().next().unwrap_or(Value::Null))),
            Rows::Series(s) => s.next(db),
        }
    }
}

impl srf::Function {
    fn is_series(&self) -> bool {
        self.name == "generate_series" && self.user.is_none() && self.table.is_none() && self.record.is_empty()
    }

    /// The series that a call of `generate_series` makes, `None` for any
    /// other function.
    pub fn series(&self, engine: &query::Execution, outer: &[Value], finished: &[Value]) -> Result<Option<Series>, SqlError> {
        if !self.is_series() { return Ok(None); }
        let mut args = Vec::new();
        for b in &self.args {
            let v = eval(engine, b, outer, finished)?;
            if v.is_null() { return Ok(None); }
            args.push(v);
        }
        Ok(Some(Series::new(&args)?))
    }

    /// Its rows, made as they are asked for if that is possible.
    pub fn lazy(&self, engine: &query::Execution, outer: &[Value], finished: &[Value]) -> Result<Rows, SqlError> {
        if self.is_series() {
            return Ok(match self.series(engine, outer, finished)? {
                Some(s) => Rows::Series(s),
                None => Rows::Made(Vec::new().into_iter()),
            });
        }
        Ok(Rows::Made(self.rows(engine, outer, finished)?.into_iter()))
    }
}

impl srf::Zip {
    /// The only function of the list, if that is `generate_series`.
    pub fn only_series(&self) -> Option<&srf::Function> {
        match self.parts.as_slice() {
            [(f, 1)] if !self.ord && f.is_series() => Some(f),
            _ => None,
        }
    }
}

/// All of a series, counted in the statement's memory.
pub fn all(db: &Engine, args: &[Value]) -> Result<Vec<Row>, SqlError> {
    let mut series = Series::new(args)?;
    let mut out = Vec::new();
    while let Some(v) = series.next(db)? {
        db.check_cancel()?;
        let row = vec![v];
        db.memory.add(crate::memory::row_bytes(&row))?;
        out.push(row);
    }
    Ok(out)
}
