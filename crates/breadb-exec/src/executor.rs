use std::{cmp::Ordering, collections::VecDeque, sync::Arc};

use breadb_core::{PageId, Result, Tuple, Value};
use breadb_planner::{BoundExpr, BoundProjection, eval_bound_expr};
use breadb_storage::BufferPoolManager;

use crate::heap::read_page_tuples;

/// Volcano-style pull-based physical execution operator.
pub trait Executor {
    fn next(&mut self) -> Result<Option<Tuple>>;
}

pub struct SeqScanExecutor {
    bpm: Arc<BufferPoolManager>,
    next_page_id: PageId,
    buffer: VecDeque<Tuple>,
}

impl SeqScanExecutor {
    pub fn new(bpm: Arc<BufferPoolManager>, first_page_id: PageId) -> Self {
        Self {
            bpm,
            next_page_id: first_page_id,
            buffer: VecDeque::new(),
        }
    }
}

impl Executor for SeqScanExecutor {
    fn next(&mut self) -> Result<Option<Tuple>> {
        while self.buffer.is_empty() && self.next_page_id.is_valid() {
            let (next_pid, rows) = read_page_tuples(self.next_page_id, &self.bpm)?;
            self.next_page_id = next_pid;
            self.buffer.extend(rows);
        }
        Ok(self.buffer.pop_front())
    }
}

pub struct FilterExecutor {
    child: Box<dyn Executor>,
    predicate: BoundExpr,
}

impl FilterExecutor {
    pub fn new(child: Box<dyn Executor>, predicate: BoundExpr) -> Self {
        Self { child, predicate }
    }
}

impl Executor for FilterExecutor {
    fn next(&mut self) -> Result<Option<Tuple>> {
        while let Some(tuple) = self.child.next()? {
            if matches!(
                eval_bound_expr(&self.predicate, &tuple.values)?,
                Value::Boolean(true)
            ) {
                return Ok(Some(tuple));
            }
        }
        Ok(None)
    }
}

pub struct SortExecutor {
    child: Box<dyn Executor>,
    order_by: Vec<(usize, bool)>,
    sorted: Option<VecDeque<Tuple>>,
}

impl SortExecutor {
    pub fn new(child: Box<dyn Executor>, order_by: Vec<(usize, bool)>) -> Self {
        Self {
            child,
            order_by,
            sorted: None,
        }
    }
}

impl Executor for SortExecutor {
    fn next(&mut self) -> Result<Option<Tuple>> {
        if self.sorted.is_none() {
            let mut rows = Vec::new();
            while let Some(t) = self.child.next()? {
                rows.push(t);
            }
            rows.sort_by(|a, b| compare_tuples(a, b, &self.order_by));
            self.sorted = Some(VecDeque::from(rows));
        }
        Ok(self.sorted.as_mut().unwrap().pop_front())
    }
}

fn compare_tuples(a: &Tuple, b: &Tuple, order_by: &[(usize, bool)]) -> Ordering {
    for &(col_idx, asc) in order_by {
        let va = a.values.get(col_idx).unwrap_or(&Value::Null);
        let vb = b.values.get(col_idx).unwrap_or(&Value::Null);
        let ord = match (va.is_null(), vb.is_null()) {
            (true, true) => Ordering::Equal,
            (true, false) => Ordering::Greater,
            (false, true) => Ordering::Less,
            (false, false) => va.sql_cmp(vb).unwrap_or(Ordering::Equal),
        };
        let directed = if asc { ord } else { ord.reverse() };
        if directed != Ordering::Equal {
            return directed;
        }
    }
    Ordering::Equal
}

pub struct ProjectionExecutor {
    child: Box<dyn Executor>,
    projections: Vec<BoundProjection>,
}

impl ProjectionExecutor {
    pub fn new(child: Box<dyn Executor>, projections: Vec<BoundProjection>) -> Self {
        Self { child, projections }
    }
}

impl Executor for ProjectionExecutor {
    fn next(&mut self) -> Result<Option<Tuple>> {
        let Some(tuple) = self.child.next()? else {
            return Ok(None);
        };
        let mut out = Vec::with_capacity(self.projections.len());
        for proj in &self.projections {
            out.push(eval_bound_expr(&proj.expr, &tuple.values)?);
        }
        Ok(Some(Tuple {
            row_id: tuple.row_id,
            values: out,
        }))
    }
}

pub struct LimitExecutor {
    child: Box<dyn Executor>,
    remaining: usize,
}

impl LimitExecutor {
    pub fn new(child: Box<dyn Executor>, limit: usize) -> Self {
        Self {
            child,
            remaining: limit,
        }
    }
}

impl Executor for LimitExecutor {
    fn next(&mut self) -> Result<Option<Tuple>> {
        if self.remaining == 0 {
            return Ok(None);
        }
        match self.child.next()? {
            Some(t) => {
                self.remaining -= 1;
                Ok(Some(t))
            }
            None => Ok(None),
        }
    }
}
