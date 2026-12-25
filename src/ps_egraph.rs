//! Equality-saturation optimizer for the shared PostScript IR.
//!
//! The pass is an egg-style e-graph: expression nodes are hash-consed into
//! e-classes, rewrite rules are applied to fixpoint, and extraction picks the
//! cheapest term per class.  It targets the straight-line numeric stack
//! fragments shared by the VM and the wasm JIT (constant folding, idempotent
//! unary chains and double negation on statically numeric values).  Every
//! rewrite is bit-exact for `f32` and preserves the operand-stack effect, so
//! the optimized IR runs identically on both engines.

use std::collections::{HashMap, HashSet};

use crate::ps_ir::{Inst, InstKind, OpCode, PsProgram, SourceSpan};

const MAX_WINDOW_INSTS: usize = 512;
const MAX_SATURATION_ITERS: usize = 16;
const MAX_EXPR_DEPTH: usize = 128;

/// Counters returned by [`optimize_program`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct OptimizeStats {
    pub instructions_before: usize,
    pub instructions_after: usize,
    pub windows_scanned: usize,
    pub windows_rewritten: usize,
    pub peephole_rewrites: usize,
    pub constant_windows: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum ENode {
    Num(u32),
    Var(u32),
    Unary(OpCode, u32),
    Binary(OpCode, u32, u32),
}

#[derive(Clone, Debug, PartialEq)]
enum PendingInst {
    Num(f32),
    Op(OpCode),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Leaf {
    Num,
    Var(u32),
}

#[derive(Clone, Debug, PartialEq)]
enum Term {
    Num(u32),
    Var(u32),
    Op(OpCode, Vec<Term>),
}

fn emit_term(term: &Term, out: &mut Vec<PendingInst>, leaves: &mut Vec<Leaf>) {
    match term {
        Term::Num(bits) => {
            out.push(PendingInst::Num(f32::from_bits(*bits)));
            leaves.push(Leaf::Num);
        }
        Term::Var(index) => leaves.push(Leaf::Var(*index)),
        Term::Op(op, args) => {
            for arg in args {
                emit_term(arg, out, leaves);
            }
            out.push(PendingInst::Op(*op));
        }
    }
}

/// Verifies that the postfix instruction stream computes exactly `term` from
/// the external values already present on the stack (top-down `Var(0)`,
/// `Var(1)`, ...).  This rejects any extracted term that would consume stack
/// slots in the wrong order.
fn term_matches_stack(term: &Term, pending: &[PendingInst]) -> bool {
    let var_count = pending_vars(term);
    let mut stack: Vec<Term> = (0..var_count).rev().map(Term::Var).collect();
    for inst in pending {
        match inst {
            PendingInst::Num(value) => stack.push(Term::Num(value.to_bits())),
            PendingInst::Op(op) => {
                let Some(arity) = op_arity(*op) else {
                    return false;
                };
                let arity = arity as usize;
                if stack.len() < arity {
                    return false;
                }
                let start = stack.len() - arity;
                let args = stack.split_off(start);
                stack.push(Term::Op(*op, args));
            }
        }
    }
    stack.len() == 1 && stack[0] == *term
}

fn pending_vars(term: &Term) -> u32 {
    match term {
        Term::Num(_) => 0,
        Term::Var(index) => *index + 1,
        Term::Op(_, args) => args.iter().map(pending_vars).max().unwrap_or(0),
    }
}

fn op_arity(op: OpCode) -> Option<u8> {
    Some(match op {
        OpCode::Cvr
        | OpCode::Cvi
        | OpCode::Neg
        | OpCode::Abs
        | OpCode::Sqrt
        | OpCode::Sin
        | OpCode::Cos
        | OpCode::Ln
        | OpCode::Log
        | OpCode::Floor
        | OpCode::Ceiling
        | OpCode::Round
        | OpCode::Truncate => 1,
        OpCode::Add
        | OpCode::Sub
        | OpCode::Mul
        | OpCode::Div
        | OpCode::Idiv
        | OpCode::Mod
        | OpCode::Exp
        | OpCode::Atan => 2,
        _ => return None,
    })
}

fn is_foldable_unary(op: OpCode) -> bool {
    matches!(
        op,
        OpCode::Cvr
            | OpCode::Cvi
            | OpCode::Neg
            | OpCode::Abs
            | OpCode::Sqrt
            | OpCode::Floor
            | OpCode::Ceiling
            | OpCode::Round
            | OpCode::Truncate
    )
}

fn is_foldable_binary(op: OpCode) -> bool {
    matches!(
        op,
        OpCode::Add | OpCode::Sub | OpCode::Mul | OpCode::Div | OpCode::Idiv
    )
}

fn is_idempotent(op: OpCode) -> bool {
    matches!(
        op,
        OpCode::Cvr
            | OpCode::Cvi
            | OpCode::Abs
            | OpCode::Floor
            | OpCode::Ceiling
            | OpCode::Round
            | OpCode::Truncate
    )
}

fn fold_unary(op: OpCode, x: f32) -> Option<f32> {
    Some(match op {
        OpCode::Cvr => x,
        OpCode::Cvi => x as i32 as f32,
        OpCode::Neg => -x,
        OpCode::Abs => x.abs(),
        OpCode::Sqrt => x.max(0.0).sqrt(),
        OpCode::Floor => x.floor(),
        OpCode::Ceiling => x.ceil(),
        OpCode::Round => {
            if x.abs() >= 8_388_608.0 {
                x
            } else {
                (x + 0.5).floor()
            }
        }
        OpCode::Truncate => x.trunc(),
        _ => return None,
    })
}

fn fold_binary(op: OpCode, a: f32, b: f32) -> Option<f32> {
    Some(match op {
        OpCode::Add => a + b,
        OpCode::Sub => a - b,
        OpCode::Mul => a * b,
        OpCode::Div => a / b,
        OpCode::Idiv => (a / b).trunc(),
        _ => return None,
    })
}

fn node_is_numeric(node: &ENode) -> bool {
    matches!(node, ENode::Num(_) | ENode::Unary(..) | ENode::Binary(..))
}

#[derive(Default)]
struct EGraph {
    parent: Vec<u32>,
    nodes: Vec<ENode>,
    numeric: Vec<bool>,
    hashcons: HashMap<ENode, u32>,
}

impl EGraph {
    fn new() -> Self {
        Self::default()
    }

    fn find(&self, mut id: u32) -> u32 {
        while self.parent[id as usize] != id {
            id = self.parent[id as usize];
        }
        id
    }

    fn canon(&self, node: ENode) -> ENode {
        match node {
            ENode::Num(bits) => ENode::Num(bits),
            ENode::Var(index) => ENode::Var(index),
            ENode::Unary(op, arg) => ENode::Unary(op, self.find(arg)),
            ENode::Binary(op, lhs, rhs) => ENode::Binary(op, self.find(lhs), self.find(rhs)),
        }
    }

    fn add(&mut self, node: ENode) -> u32 {
        let node = self.canon(node);
        if let Some(&id) = self.hashcons.get(&node) {
            return self.find(id);
        }
        let id = self.parent.len() as u32;
        self.parent.push(id);
        self.nodes.push(node.clone());
        self.numeric.push(node_is_numeric(&node));
        self.hashcons.insert(node, id);
        id
    }

    fn union(&mut self, a: u32, b: u32) -> bool {
        let ra = self.find(a);
        let rb = self.find(b);
        if ra == rb {
            return false;
        }
        let (root, child) = if ra < rb { (ra, rb) } else { (rb, ra) };
        self.parent[child as usize] = root;
        self.numeric[root as usize] |= self.numeric[child as usize];
        true
    }

    fn is_numeric(&self, class: u32) -> bool {
        self.numeric[self.find(class) as usize]
    }

    fn rebuild(&mut self) {
        loop {
            let mut canonical = Vec::with_capacity(self.nodes.len());
            for node in &self.nodes {
                canonical.push(self.canon(*node));
            }
            let mut hashcons: HashMap<ENode, u32> = HashMap::with_capacity(self.nodes.len());
            let mut merged = false;
            for (index, node) in canonical.into_iter().enumerate() {
                let class = self.find(index as u32);
                if let Some(&previous) = hashcons.get(&node) {
                    let previous_root = self.find(previous);
                    if previous_root != class {
                        let (root, child) = if previous_root < class {
                            (previous_root, class)
                        } else {
                            (class, previous_root)
                        };
                        self.parent[child as usize] = root;
                        self.numeric[root as usize] |= self.numeric[child as usize];
                        merged = true;
                        hashcons.insert(node, root);
                    }
                } else {
                    hashcons.insert(node, class);
                }
            }
            self.hashcons = hashcons;
            if !merged {
                break;
            }
        }
    }

    fn all_nodes(&self) -> Vec<(u32, ENode)> {
        let mut seen: HashSet<(u32, ENode)> = HashSet::new();
        let mut out = Vec::with_capacity(self.nodes.len());
        for index in 0..self.nodes.len() {
            let class = self.find(index as u32);
            let node = self.canon(self.nodes[index].clone());
            if seen.insert((class, node.clone())) {
                out.push((class, node));
            }
        }
        out
    }

    fn by_class(nodes: &[(u32, ENode)]) -> HashMap<u32, Vec<ENode>> {
        let mut map: HashMap<u32, Vec<ENode>> = HashMap::new();
        for (class, node) in nodes {
            map.entry(*class).or_default().push(node.clone());
        }
        map
    }

    fn saturate(&mut self) {
        for _ in 0..MAX_SATURATION_ITERS {
            self.rebuild();
            let all = self.all_nodes();
            let map = Self::by_class(&all);
            let mut changed = false;
            for (class, node) in all {
                match node {
                    ENode::Num(_) | ENode::Var(_) => {}
                    ENode::Unary(op, arg) => {
                        if is_foldable_unary(op) {
                            if let Some(bits) = class_const(&map, arg) {
                                if let Some(value) = fold_unary(op, f32::from_bits(bits)) {
                                    let result = self.add(ENode::Num(value.to_bits()));
                                    if self.union(class, result) {
                                        changed = true;
                                    }
                                }
                            }
                        }
                        if is_idempotent(op) && class_has_unary(&map, arg, op) {
                            if self.union(class, arg) {
                                changed = true;
                            }
                        }
                        match op {
                            OpCode::Neg => {
                                if let Some(inner) = class_unary_arg(&map, arg, OpCode::Neg) {
                                    if self.is_numeric(inner) && self.union(class, inner) {
                                        changed = true;
                                    }
                                }
                            }
                            OpCode::Abs => {
                                if let Some(inner) = class_unary_arg(&map, arg, OpCode::Neg) {
                                    if self.is_numeric(inner) {
                                        let simplified = self.add(ENode::Unary(OpCode::Abs, inner));
                                        if self.union(class, simplified) {
                                            changed = true;
                                        }
                                    }
                                }
                            }
                            OpCode::Cvr => {
                                // Cvr on an already-numeric expression is the
                                // identity; this also covers Cvr(Cvi(x)).
                                if self.is_numeric(arg) && self.union(class, arg) {
                                    changed = true;
                                }
                            }
                            _ => {}
                        }
                    }
                    ENode::Binary(op, lhs, rhs) => {
                        if is_foldable_binary(op) {
                            if let (Some(left_bits), Some(right_bits)) =
                                (class_const(&map, lhs), class_const(&map, rhs))
                            {
                                if let Some(value) = fold_binary(
                                    op,
                                    f32::from_bits(left_bits),
                                    f32::from_bits(right_bits),
                                ) {
                                    let result = self.add(ENode::Num(value.to_bits()));
                                    if self.union(class, result) {
                                        changed = true;
                                    }
                                }
                            }
                        }
                    }
                }
            }
            if !changed {
                break;
            }
        }
        self.rebuild();
    }

    fn extract_emitted(&self, class: u32) -> Option<Vec<PendingInst>> {
        let all = self.all_nodes();
        let n = self.parent.len();
        let mut cost: Vec<Option<u32>> = vec![None; n];
        let mut choice: Vec<Option<ENode>> = vec![None; n];
        let iterations = all.len().saturating_add(n).saturating_add(4);
        for _ in 0..iterations {
            let mut changed = false;
            for (class, node) in &all {
                let candidate = match node {
                    ENode::Num(_) => Some(1u32),
                    ENode::Var(_) => Some(0u32),
                    ENode::Unary(_, arg) => {
                        cost[self.find(*arg) as usize].map(|value| value.saturating_add(1))
                    }
                    ENode::Binary(_, lhs, rhs) => {
                        match (
                            cost[self.find(*lhs) as usize],
                            cost[self.find(*rhs) as usize],
                        ) {
                            (Some(a), Some(b)) => Some(a.saturating_add(b).saturating_add(1)),
                            _ => None,
                        }
                    }
                };
                if let Some(candidate) = candidate {
                    if cost[*class as usize].map_or(true, |old| candidate < old) {
                        cost[*class as usize] = Some(candidate);
                        choice[*class as usize] = Some(node.clone());
                        changed = true;
                    }
                }
            }
            if !changed {
                break;
            }
        }
        let root = self.find(class);
        let expected_cost = cost[root as usize]?;
        let mut depth = 0usize;
        let term = self.build_term(root, &choice, &mut depth)?;
        let mut out = Vec::new();
        let mut leaves = Vec::new();
        emit_term(&term, &mut out, &mut leaves);
        if out.len() as u32 != expected_cost
            || !valid_leaf_order(&leaves)
            || !term_matches_stack(&term, &out)
        {
            return None;
        }
        Some(out)
    }

    fn build_term(&self, class: u32, choice: &[Option<ENode>], depth: &mut usize) -> Option<Term> {
        if *depth > MAX_EXPR_DEPTH {
            return None;
        }
        let root = self.find(class);
        let node = choice.get(root as usize)?.clone()?;
        *depth += 1;
        let term = match node {
            ENode::Num(bits) => Term::Num(bits),
            ENode::Var(index) => Term::Var(index),
            ENode::Unary(op, arg) => {
                let child = self.build_term(arg, choice, depth)?;
                Term::Op(op, vec![child])
            }
            ENode::Binary(op, lhs, rhs) => {
                let left = self.build_term(lhs, choice, depth)?;
                let right = self.build_term(rhs, choice, depth)?;
                Term::Op(op, vec![left, right])
            }
        };
        *depth -= 1;
        Some(term)
    }
}

fn class_const(map: &HashMap<u32, Vec<ENode>>, class: u32) -> Option<u32> {
    let nodes = map.get(&class)?;
    let mut value = None;
    for node in nodes {
        if let ENode::Num(bits) = node {
            match value {
                Some(existing) if existing != *bits => return None,
                _ => value = Some(*bits),
            }
        }
    }
    value
}

fn class_unary_arg(map: &HashMap<u32, Vec<ENode>>, class: u32, op: OpCode) -> Option<u32> {
    map.get(&class)?.iter().find_map(|node| match node {
        ENode::Unary(node_op, arg) if *node_op == op => Some(*arg),
        _ => None,
    })
}

fn class_has_unary(map: &HashMap<u32, Vec<ENode>>, class: u32, op: OpCode) -> bool {
    map.get(&class)
        .map(|nodes| {
            nodes
                .iter()
                .any(|node| matches!(node, ENode::Unary(node_op, _) if *node_op == op))
        })
        .unwrap_or(false)
}

fn valid_leaf_order(leaves: &[Leaf]) -> bool {
    let var_count = leaves
        .iter()
        .filter(|leaf| matches!(leaf, Leaf::Var(_)))
        .count();
    let mut next_var = var_count as i64 - 1;
    let mut seen_const = false;
    for leaf in leaves {
        match leaf {
            Leaf::Num => seen_const = true,
            Leaf::Var(index) => {
                if seen_const || *index as i64 != next_var {
                    return false;
                }
                next_var -= 1;
            }
        }
    }
    next_var == -1
}

#[derive(Clone, Copy)]
struct LiveEntry {
    class: u32,
    slice_start: Option<usize>,
    slice_end: usize,
}

struct Replacement {
    start: usize,
    end: usize,
    insts: Vec<Inst>,
    span_pc: usize,
}

struct NumberTable {
    values: Vec<f32>,
    ids: HashMap<u32, u32>,
}

impl NumberTable {
    fn new(values: &[f32]) -> Self {
        let mut ids = HashMap::new();
        for (index, value) in values.iter().enumerate() {
            ids.entry(value.to_bits()).or_insert(index as u32);
        }
        Self {
            values: values.to_vec(),
            ids,
        }
    }

    fn value(&self, id: u32) -> Option<f32> {
        self.values.get(id as usize).copied()
    }

    fn intern(&mut self, value: f32) -> u32 {
        let bits = value.to_bits();
        if let Some(&id) = self.ids.get(&bits) {
            return id;
        }
        let id = self.values.len() as u32;
        self.values.push(value);
        self.ids.insert(bits, id);
        id
    }
}

fn flush_window(
    graph: &mut EGraph,
    stack: &mut Vec<LiveEntry>,
    window_len: &mut usize,
    next_var: &mut u32,
    replacements: &mut Vec<Replacement>,
    numbers: &mut NumberTable,
    stats: &mut OptimizeStats,
) {
    if *window_len > 0 {
        stats.windows_scanned += 1;
        graph.saturate();
        let live: Vec<LiveEntry> = stack.drain(..).collect();
        for entry in live {
            let Some(start) = entry.slice_start else {
                continue;
            };
            if entry.slice_end <= start {
                continue;
            }
            let old_len = entry.slice_end - start;
            let Some(pending) = graph.extract_emitted(graph.find(entry.class)) else {
                continue;
            };
            if pending.len() >= old_len {
                continue;
            }
            let insts = pending
                .into_iter()
                .map(|inst| match inst {
                    PendingInst::Num(value) => Inst::number(numbers.intern(value)),
                    PendingInst::Op(op) => Inst::op(op),
                })
                .collect();
            replacements.push(Replacement {
                start,
                end: entry.slice_end,
                insts,
                span_pc: start,
            });
            stats.windows_rewritten += 1;
        }
        *window_len = 0;
        *next_var = 0;
        *graph = EGraph::new();
    }
}

fn optimize_proc(
    program: &PsProgram,
    insts: &[Inst],
    numbers: &mut NumberTable,
    stats: &mut OptimizeStats,
) -> Vec<Replacement> {
    let mut replacements = Vec::new();
    let mut graph = EGraph::new();
    let mut stack: Vec<LiveEntry> = Vec::new();
    let mut next_var: u32 = 0;
    let mut window_len = 0usize;
    for (pc, inst) in insts.iter().enumerate() {
        let kind = inst.decode();
        let supported = match kind {
            InstKind::Number(id) => {
                if let Some(value) = program.number(id) {
                    let class = graph.add(ENode::Num(value.to_bits()));
                    stack.push(LiveEntry {
                        class,
                        slice_start: Some(pc),
                        slice_end: pc + 1,
                    });
                    window_len += 1;
                    true
                } else {
                    false
                }
            }
            InstKind::Op(op) => {
                if let Some(arity) = op_arity(op) {
                    if arity == 1 {
                        let arg = pop_entry(&mut stack, &mut graph, &mut next_var);
                        let start = arg.slice_start.unwrap_or(pc);
                        let class = graph.add(ENode::Unary(op, arg.class));
                        stack.push(LiveEntry {
                            class,
                            slice_start: Some(start),
                            slice_end: pc + 1,
                        });
                    } else {
                        let rhs = pop_entry(&mut stack, &mut graph, &mut next_var);
                        let lhs = pop_entry(&mut stack, &mut graph, &mut next_var);
                        let start = match (lhs.slice_start, rhs.slice_start) {
                            (Some(a), Some(b)) => Some(a.min(b)),
                            (Some(a), None) | (None, Some(a)) => Some(a),
                            (None, None) => Some(pc),
                        };
                        let class = graph.add(ENode::Binary(op, lhs.class, rhs.class));
                        stack.push(LiveEntry {
                            class,
                            slice_start: start,
                            slice_end: pc + 1,
                        });
                    }
                    window_len += 1;
                    true
                } else {
                    false
                }
            }
            _ => false,
        };
        if !supported || window_len >= MAX_WINDOW_INSTS {
            flush_window(
                &mut graph,
                &mut stack,
                &mut window_len,
                &mut next_var,
                &mut replacements,
                numbers,
                stats,
            );
        }
    }
    flush_window(
        &mut graph,
        &mut stack,
        &mut window_len,
        &mut next_var,
        &mut replacements,
        numbers,
        stats,
    );
    replacements.sort_by_key(|replacement| replacement.start);
    replacements
}

fn pop_entry(stack: &mut Vec<LiveEntry>, graph: &mut EGraph, next_var: &mut u32) -> LiveEntry {
    if let Some(entry) = stack.pop() {
        return entry;
    }
    let class = graph.add(ENode::Var(*next_var));
    *next_var += 1;
    LiveEntry {
        class,
        slice_start: None,
        slice_end: 0,
    }
}

#[derive(Clone, Copy)]
enum PeepholeAction {
    Remove(usize),
    Replace(usize, [Option<f32>; 2], [Option<OpCode>; 2]),
}

fn integer_constant(numbers: &NumberTable, id: u32) -> Option<i32> {
    let value = numbers.value(id)?;
    if !value.is_finite() || value.fract() != 0.0 {
        return None;
    }
    Some(value as i32)
}

fn fold_constant_peepholes(
    insts: Vec<Inst>,
    spans: Option<Vec<SourceSpan>>,
    numbers: &mut NumberTable,
    stats: &mut OptimizeStats,
) -> (Vec<Inst>, Vec<SourceSpan>) {
    let mut cur_insts = insts;
    let had_spans = spans.is_some();
    let mut cur_spans = spans;
    loop {
        let keep_spans = cur_spans.is_some();
        let mut out_insts = Vec::with_capacity(cur_insts.len());
        let mut out_spans = Vec::with_capacity(cur_insts.len());
        let mut index = 0usize;
        let mut changed = false;
        while index < cur_insts.len() {
            let action = plan_peephole(&cur_insts[index..], numbers);
            if let Some(action) = action {
                let consumed = match action {
                    PeepholeAction::Remove(consumed) => consumed,
                    PeepholeAction::Replace(consumed, ..) => consumed,
                };
                if consumed > 0 && index + consumed <= cur_insts.len() {
                    match action {
                        PeepholeAction::Remove(_) => {}
                        PeepholeAction::Replace(_, values, ops) => {
                            for value in values.into_iter().flatten() {
                                out_insts.push(Inst::number(numbers.intern(value)));
                                if keep_spans {
                                    out_spans.push(cur_spans.as_ref().unwrap()[index]);
                                }
                            }
                            for op in ops.into_iter().flatten() {
                                out_insts.push(Inst::op(op));
                                if keep_spans {
                                    out_spans.push(cur_spans.as_ref().unwrap()[index]);
                                }
                            }
                        }
                    }
                    stats.peephole_rewrites += 1;
                    index += consumed;
                    changed = true;
                    continue;
                }
            }
            out_insts.push(cur_insts[index]);
            if keep_spans {
                out_spans.push(cur_spans.as_ref().unwrap()[index]);
            }
            index += 1;
        }
        cur_insts = out_insts;
        cur_spans = if keep_spans { Some(out_spans) } else { None };
        if !changed {
            break;
        }
    }
    (
        cur_insts,
        if had_spans {
            cur_spans.unwrap_or_default()
        } else {
            Vec::new()
        },
    )
}

fn plan_peephole(slice: &[Inst], numbers: &NumberTable) -> Option<PeepholeAction> {
    let kind0 = slice.first()?.decode();
    // Exch Dup Exch == Exch Dup (the trailing Exch swaps equal top values).
    if slice.len() >= 3 {
        if let (InstKind::Op(OpCode::Exch), InstKind::Op(OpCode::Dup), InstKind::Op(OpCode::Exch)) =
            (kind0, slice[1].decode(), slice[2].decode())
        {
            return Some(PeepholeAction::Replace(
                3,
                [None, None],
                [Some(OpCode::Exch), Some(OpCode::Dup)],
            ));
        }
    }
    // Number a; Number b; Exch; Op(binary) -> folded constant.
    if slice.len() >= 4 {
        if let (
            InstKind::Number(id_a),
            InstKind::Number(id_b),
            InstKind::Op(OpCode::Exch),
            InstKind::Op(op),
        ) = (
            kind0,
            slice[1].decode(),
            slice[2].decode(),
            slice[3].decode(),
        ) {
            if is_foldable_binary(op) {
                if let (Some(a), Some(b)) = (numbers.value(id_a), numbers.value(id_b)) {
                    if let Some(result) = fold_binary(op, b, a) {
                        return Some(PeepholeAction::Replace(
                            4,
                            [Some(result), None],
                            [None, None],
                        ));
                    }
                }
            }
        }
    }
    // Number c; Dup; foldable binary -> c op c.
    if slice.len() >= 3 {
        if let (InstKind::Number(id), InstKind::Op(OpCode::Dup), InstKind::Op(op)) =
            (kind0, slice[1].decode(), slice[2].decode())
        {
            if let Some(value) = numbers.value(id) {
                if is_foldable_binary(op) {
                    if let Some(result) = fold_binary(op, value, value) {
                        return Some(PeepholeAction::Replace(
                            3,
                            [Some(result), None],
                            [None, None],
                        ));
                    }
                }
                if is_foldable_unary(op) {
                    if let Some(result) = fold_unary(op, value) {
                        return Some(PeepholeAction::Replace(
                            3,
                            [Some(value), Some(result)],
                            [None, None],
                        ));
                    }
                }
            }
        }
    }
    // Number a; Number b; Exch -> push b then a.
    if slice.len() >= 3 {
        if let (InstKind::Number(id_a), InstKind::Number(id_b), InstKind::Op(OpCode::Exch)) =
            (kind0, slice[1].decode(), slice[2].decode())
        {
            if let (Some(a), Some(b)) = (numbers.value(id_a), numbers.value(id_b)) {
                return Some(PeepholeAction::Replace(3, [Some(b), Some(a)], [None, None]));
            }
        }
    }
    // Number a; Number b; foldable binary -> folded constant.
    if slice.len() >= 3 {
        if let (InstKind::Number(id_a), InstKind::Number(id_b), InstKind::Op(op)) =
            (kind0, slice[1].decode(), slice[2].decode())
        {
            if is_foldable_binary(op) {
                if let (Some(a), Some(b)) = (numbers.value(id_a), numbers.value(id_b)) {
                    if let Some(result) = fold_binary(op, a, b) {
                        return Some(PeepholeAction::Replace(
                            3,
                            [Some(result), None],
                            [None, None],
                        ));
                    }
                }
            }
        }
    }
    // Number n; Number j; Roll with trivial rotation.
    if slice.len() >= 3 {
        if let (InstKind::Number(id_n), InstKind::Number(id_j), InstKind::Op(OpCode::Roll)) =
            (kind0, slice[1].decode(), slice[2].decode())
        {
            if let (Some(count), Some(shift)) = (
                integer_constant(numbers, id_n),
                integer_constant(numbers, id_j),
            ) {
                let count = count.max(0);
                if count <= 1 {
                    return Some(PeepholeAction::Remove(3));
                }
                let shift = shift.rem_euclid(count) as usize;
                if shift == 0 {
                    return Some(PeepholeAction::Remove(3));
                }
            }
        }
    }
    // Number n; Copy with a non-positive count is a no-op in Type 4 mode.
    // Do not rewrite count==1 to Dup or Index/Roll to Dup/Exch: those
    // rewrites assume enough operands are present, while the VM treats an
    // out-of-range copy/index/roll as a no-op (Type 4 underflow semantics).
    if slice.len() >= 2 {
        if let (InstKind::Number(id), InstKind::Op(OpCode::Copy)) = (kind0, slice[1].decode()) {
            if let Some(count) = integer_constant(numbers, id) {
                if count <= 0 {
                    return Some(PeepholeAction::Remove(2));
                }
            }
        }
    }
    // Number c; foldable unary -> folded constant.
    if slice.len() >= 2 {
        if let (InstKind::Number(id), InstKind::Op(op)) = (kind0, slice[1].decode()) {
            if is_foldable_unary(op) {
                if let Some(value) = numbers.value(id) {
                    if let Some(result) = fold_unary(op, value) {
                        return Some(PeepholeAction::Replace(
                            2,
                            [Some(result), None],
                            [None, None],
                        ));
                    }
                }
            }
            if op == OpCode::Pop {
                return Some(PeepholeAction::Remove(2));
            }
        }
    }
    // Dup Pop / Exch Exch are stack no-ops; Exch Add/Mul commutes.
    if slice.len() >= 2 {
        if let (InstKind::Op(a), InstKind::Op(b)) = (kind0, slice[1].decode()) {
            match (a, b) {
                (OpCode::Dup, OpCode::Pop) | (OpCode::Exch, OpCode::Exch) => {
                    return Some(PeepholeAction::Remove(2));
                }
                (OpCode::Dup, OpCode::Exch) => {
                    return Some(PeepholeAction::Replace(
                        2,
                        [None, None],
                        [Some(OpCode::Dup), None],
                    ));
                }
                (OpCode::Exch, OpCode::Add) | (OpCode::Exch, OpCode::Mul) => {
                    return Some(PeepholeAction::Replace(2, [None, None], [Some(b), None]));
                }
                _ => {}
            }
        }
    }
    None
}

fn stack_int(value: f32) -> Option<i32> {
    if value.is_finite() && value.fract() == 0.0 && (-1_000_000.0..=1_000_000.0).contains(&value) {
        Some(value as i32)
    } else {
        None
    }
}

/// Feeds one instruction into a purely-local constant stack.  Returns false
/// when the instruction needs a value from the external operand stack or is
/// not a foldable numeric/stack operator, leaving `stack` untouched.
fn feed_constant_stack(kind: InstKind, stack: &mut Vec<f32>, numbers: &NumberTable) -> bool {
    let snapshot = stack.clone();
    let accepted = match kind {
        InstKind::Number(id) => {
            if let Some(value) = numbers.value(id) {
                stack.push(value);
                true
            } else {
                false
            }
        }
        InstKind::Op(op) => match op {
            OpCode::Dup => {
                if let Some(&value) = stack.last() {
                    stack.push(value);
                    true
                } else {
                    false
                }
            }
            OpCode::Exch => {
                if stack.len() >= 2 {
                    let len = stack.len();
                    stack.swap(len - 1, len - 2);
                    true
                } else {
                    false
                }
            }
            OpCode::Pop => stack.pop().is_some(),
            OpCode::Copy => {
                if let Some(raw) = stack.pop() {
                    if let Some(count) = stack_int(raw) {
                        let count = count.max(0) as usize;
                        if count == 0 {
                            true
                        } else if count <= stack.len() {
                            let len = stack.len();
                            stack.extend_from_within(len - count..);
                            true
                        } else {
                            false
                        }
                    } else {
                        false
                    }
                } else {
                    false
                }
            }
            OpCode::Index => {
                if let Some(raw) = stack.pop() {
                    if let Some(index) = stack_int(raw) {
                        let index = index.max(0) as usize;
                        if index < stack.len() {
                            let value = stack[stack.len() - 1 - index];
                            stack.push(value);
                            true
                        } else {
                            false
                        }
                    } else {
                        false
                    }
                } else {
                    false
                }
            }
            OpCode::Roll => {
                if stack.len() >= 2 {
                    let Some(shift) = stack_int(stack.pop().unwrap()) else {
                        *stack = snapshot;
                        return false;
                    };
                    let Some(count) = stack_int(stack.pop().unwrap()) else {
                        *stack = snapshot;
                        return false;
                    };
                    let count = count.max(0) as usize;
                    if count == 0 {
                        true
                    } else if count <= stack.len() {
                        let len = stack.len();
                        stack[len - count..].rotate_right(shift.rem_euclid(count as i32) as usize);
                        true
                    } else {
                        false
                    }
                } else {
                    false
                }
            }
            _ if is_foldable_unary(op) && !stack.is_empty() => {
                let value = stack.pop().unwrap();
                if let Some(result) = fold_unary(op, value) {
                    stack.push(result);
                    true
                } else {
                    false
                }
            }
            _ if is_foldable_binary(op) && stack.len() >= 2 => {
                let rhs = stack.pop().unwrap();
                let lhs = stack.pop().unwrap();
                if let Some(result) = fold_binary(op, lhs, rhs) {
                    stack.push(result);
                    true
                } else {
                    false
                }
            }
            _ => false,
        },
        _ => false,
    };
    if !accepted {
        *stack = snapshot;
    }
    accepted
}

fn flush_constant_window(
    insts: &[Inst],
    spans: &Option<Vec<SourceSpan>>,
    keep_spans: bool,
    numbers: &mut NumberTable,
    stats: &mut OptimizeStats,
    window_start: usize,
    window_end: usize,
    local: &mut Vec<f32>,
    out_insts: &mut Vec<Inst>,
    out_spans: &mut Vec<SourceSpan>,
) {
    let window_len = window_end - window_start;
    if window_len == 0 {
        return;
    }
    if local.len() < window_len {
        let span = if keep_spans {
            spans
                .as_ref()
                .and_then(|spans| spans.get(window_start).copied())
                .unwrap_or(SourceSpan::UNKNOWN)
        } else {
            SourceSpan::UNKNOWN
        };
        for value in local.iter().copied() {
            out_insts.push(Inst::number(numbers.intern(value)));
            if keep_spans {
                out_spans.push(span);
            }
        }
        stats.constant_windows += 1;
    } else {
        for index in window_start..window_end {
            out_insts.push(insts[index]);
            if keep_spans {
                out_spans.push(
                    spans
                        .as_ref()
                        .and_then(|spans| spans.get(index).copied())
                        .unwrap_or(SourceSpan::UNKNOWN),
                );
            }
        }
    }
    local.clear();
}

fn fold_constant_windows(
    insts: Vec<Inst>,
    spans: Option<Vec<SourceSpan>>,
    numbers: &mut NumberTable,
    stats: &mut OptimizeStats,
) -> (Vec<Inst>, Vec<SourceSpan>) {
    let keep_spans = spans.is_some();
    let mut out_insts = Vec::with_capacity(insts.len());
    let mut out_spans = Vec::with_capacity(insts.len());
    let mut local: Vec<f32> = Vec::new();
    let mut window_start = 0usize;
    let mut pc = 0usize;

    while pc < insts.len() {
        let mut candidate = local.clone();
        if feed_constant_stack(insts[pc].decode(), &mut candidate, numbers) {
            local = candidate;
            pc += 1;
            continue;
        }
        flush_constant_window(
            &insts,
            &spans,
            keep_spans,
            numbers,
            stats,
            window_start,
            pc,
            &mut local,
            &mut out_insts,
            &mut out_spans,
        );
        out_insts.push(insts[pc]);
        if keep_spans {
            out_spans.push(
                spans
                    .as_ref()
                    .and_then(|spans| spans.get(pc).copied())
                    .unwrap_or(SourceSpan::UNKNOWN),
            );
        }
        pc += 1;
        window_start = pc;
    }
    flush_constant_window(
        &insts,
        &spans,
        keep_spans,
        numbers,
        stats,
        window_start,
        pc,
        &mut local,
        &mut out_insts,
        &mut out_spans,
    );
    (out_insts, if keep_spans { out_spans } else { Vec::new() })
}

/// Runs equality saturation over every procedure and returns the optimized
/// program plus rewrite statistics.
pub fn optimize_program(program: &PsProgram) -> (PsProgram, OptimizeStats) {
    let original_numbers = program.number_table().to_vec();
    let mut numbers = NumberTable::new(&original_numbers);
    let span_mode = program.has_spans();
    let mut stats = OptimizeStats::default();
    let mut bodies = Vec::with_capacity(program.proc_count());
    for proc in 0..program.proc_count() as u32 {
        let insts: Vec<Inst> = program.instructions(proc).collect();
        stats.instructions_before += insts.len();
        let orig_spans: Vec<SourceSpan> = (0..insts.len() as u32)
            .map(|pc| program.span(proc, pc).unwrap_or(SourceSpan::UNKNOWN))
            .collect();
        let replacements = optimize_proc(program, &insts, &mut numbers, &mut stats);
        let mut out_insts = Vec::new();
        let mut out_spans = Vec::new();
        let mut cursor = 0usize;
        for replacement in replacements {
            if replacement.start < cursor
                || replacement.end > insts.len()
                || replacement.start >= replacement.end
            {
                continue;
            }
            for pc in cursor..replacement.start {
                out_insts.push(insts[pc]);
                out_spans.push(orig_spans[pc]);
            }
            let span = orig_spans
                .get(replacement.span_pc)
                .copied()
                .unwrap_or(SourceSpan::UNKNOWN);
            for inst in replacement.insts {
                out_insts.push(inst);
                out_spans.push(span);
            }
            cursor = replacement.end;
        }
        for pc in cursor..insts.len() {
            out_insts.push(insts[pc]);
            out_spans.push(orig_spans[pc]);
        }
        let (out_insts, out_spans) = fold_constant_peepholes(
            out_insts,
            if span_mode { Some(out_spans) } else { None },
            &mut numbers,
            &mut stats,
        );
        let (out_insts, out_spans) = fold_constant_windows(
            out_insts,
            if span_mode { Some(out_spans) } else { None },
            &mut numbers,
            &mut stats,
        );
        stats.instructions_after += out_insts.len();
        bodies.push((out_insts, if span_mode { out_spans } else { Vec::new() }));
    }
    let extra_numbers = numbers.values[original_numbers.len()..].to_vec();
    let rebuilt = program.rebuild_from_bodies(bodies, &extra_numbers);
    (rebuilt, stats)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ps_vm::{parse_ps_program, RunOutcome, Value, Vm};
    use std::sync::Arc;

    fn program(source: &str) -> PsProgram {
        let tokens = parse_ps_program(source).expect("parse");
        crate::ps_ir::compile_tokens(&tokens)
    }

    fn eval_type4(program: &PsProgram, inputs: &[f32], outputs: usize) -> Vec<f32> {
        let mut vm = Vm::new_type4();
        for value in inputs {
            vm.push(Value::Number(*value));
        }
        vm.push_compiled(Arc::new(program.clone()));
        assert_eq!(vm.run().expect("run"), RunOutcome::Completed);
        let numbers: Vec<f32> = vm.operands().iter().filter_map(Value::as_number).collect();
        let skip = numbers.len().saturating_sub(outputs);
        numbers[skip..].to_vec()
    }

    #[test]
    fn constant_folding_shrinks_ir_and_preserves_result() {
        let original = program("1 2 add 3 4 mul add");
        let (optimized, stats) = optimize_program(&original);
        assert!(stats.instructions_after < stats.instructions_before);
        assert_eq!(original.instructions(original.entry()).count(), 7);
        assert_eq!(optimized.instructions(optimized.entry()).count(), 1);
        assert_eq!(
            eval_type4(&original, &[], 1),
            eval_type4(&optimized, &[], 1)
        );
        assert_eq!(eval_type4(&optimized, &[], 1), vec![15.0]);
    }

    #[test]
    fn constant_dup_shader_chains_fold_to_one_literal() {
        for (source, expected, len) in [
            ("2 dup mul", 4.0f32, 1usize),
            ("1 2 add dup mul", 9.0, 1),
            ("2 dup mul dup mul", 16.0, 1),
        ] {
            let original = program(source);
            let (optimized, stats) = optimize_program(&original);
            assert_eq!(
                optimized.instructions(optimized.entry()).count(),
                len,
                "source: {source}"
            );
            assert!(stats.peephole_rewrites > 0, "source: {source}");
            assert_eq!(eval_type4(&original, &[], 1), vec![expected]);
            assert_eq!(eval_type4(&optimized, &[], 1), vec![expected]);
            let (again, again_stats) = optimize_program(&optimized);
            assert_eq!(again, optimized, "source: {source}");
            assert_eq!(
                again_stats.instructions_after,
                again_stats.instructions_before
            );
            assert_eq!(again_stats.peephole_rewrites, 0);
            assert_eq!(again_stats.windows_rewritten, 0);
        }
    }

    #[test]
    fn nested_abs_and_numeric_double_neg_are_simplified() {
        let original = program("abs abs");
        let (optimized, stats) = optimize_program(&original);
        assert_eq!(stats.instructions_after, 1);
        for value in [-3.5f32, -0.0, 0.0, 2.25] {
            let a = eval_type4(&original, &[value], 1);
            let b = eval_type4(&optimized, &[value], 1);
            assert_eq!(a[0].to_bits(), b[0].to_bits());
        }

        let original = program("cvr neg neg");
        let (optimized, _) = optimize_program(&original);
        assert!(optimized.instructions(optimized.entry()).count() < 3);
        for value in [-3.5f32, 0.0, 7.0] {
            assert_eq!(
                eval_type4(&original, &[value], 1),
                eval_type4(&optimized, &[value], 1)
            );
        }
    }

    #[test]
    fn external_expression_keeps_stack_effect_and_order() {
        let original = program("1 2 add mul");
        let (optimized, stats) = optimize_program(&original);
        assert!(stats.instructions_after < stats.instructions_before);
        for value in [-4.0f32, 0.5, 11.0] {
            assert_eq!(
                eval_type4(&original, &[value], 1),
                eval_type4(&optimized, &[value], 1)
            );
        }

        let original = program("sub");
        let (optimized, _) = optimize_program(&original);
        for (a, b) in [(7.0f32, 3.0f32), (-1.0, 2.5)] {
            assert_eq!(
                eval_type4(&original, &[a, b], 1),
                eval_type4(&optimized, &[a, b], 1)
            );
        }
    }

    #[test]
    fn multiple_live_values_are_replaced_independently() {
        let original = program("1 2 add 3 4 mul");
        let (optimized, _) = optimize_program(&original);
        assert_eq!(eval_type4(&original, &[], 2), vec![3.0, 12.0]);
        assert_eq!(eval_type4(&optimized, &[], 2), vec![3.0, 12.0]);
        assert!(optimized.instructions(optimized.entry()).count() < 6);
    }

    #[test]
    fn mode_sensitive_mod_is_never_folded() {
        let original = program("5 3 mod");
        let (optimized, _) = optimize_program(&original);
        assert_eq!(optimized, original);
    }

    #[test]
    fn double_negation_on_external_value_is_preserved() {
        let original = program("neg neg");
        let (optimized, _) = optimize_program(&original);
        assert_eq!(optimized, original);
    }

    #[test]
    fn egraph_saturation_merges_algebraic_equivalents() {
        let mut graph = EGraph::new();
        let var = graph.add(ENode::Var(0));
        let abs = graph.add(ENode::Unary(OpCode::Abs, var));
        let nested = graph.add(ENode::Unary(OpCode::Abs, abs));
        let num = graph.add(ENode::Num(1.5f32.to_bits()));
        let sum = graph.add(ENode::Binary(OpCode::Add, num, num));
        graph.saturate();
        assert_eq!(graph.find(nested), graph.find(abs));
        let three = graph.add(ENode::Num(3.0f32.to_bits()));
        assert_eq!(graph.find(sum), graph.find(three));
    }

    #[test]
    fn numeric_guard_keeps_overloaded_neg_neg() {
        let mut graph = EGraph::new();
        let var = graph.add(ENode::Var(0));
        let inner = graph.add(ENode::Unary(OpCode::Neg, var));
        let outer = graph.add(ENode::Unary(OpCode::Neg, inner));
        graph.saturate();
        assert_ne!(graph.find(outer), graph.find(var));
    }

    struct Lcg(u64);

    impl Lcg {
        fn next(&mut self) -> u64 {
            let mut x = self.0;
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            self.0 = x;
            x
        }

        fn below(&mut self, n: usize) -> usize {
            (self.next() % n.max(1) as u64) as usize
        }
    }

    fn same_float(a: f32, b: f32) -> bool {
        if a.is_nan() && b.is_nan() {
            return true;
        }
        a.to_bits() == b.to_bits()
    }

    #[test]
    fn stack_peepholes_preserve_layout_and_results() {
        let cases: &[(&str, &[f32], usize)] = &[
            ("1 2 exch sub", &[], 1),
            ("1 2 exch", &[], 2),
            ("2 dup neg add", &[], 1),
            ("2 dup neg", &[], 2),
            ("2 dup sqrt", &[], 2),
            ("2 2 roll", &[1.0, 2.0], 2),
            ("0 copy", &[5.0], 1),
            ("5 pop", &[7.0], 1),
            ("dup pop", &[9.0], 1),
            ("exch exch", &[1.0, 2.0], 2),
            ("exch add", &[1.0, 2.0], 1),
            ("exch mul", &[2.0, 4.0], 1),
        ];
        for (source, inputs, outputs) in cases {
            let original = program(source);
            let (optimized, stats) = optimize_program(&original);
            assert!(stats.peephole_rewrites > 0, "source: {source}");
            assert!(
                optimized.instructions(optimized.entry()).count()
                    < original.instructions(original.entry()).count(),
                "source: {source}"
            );
            let expected = eval_type4(&original, inputs, *outputs);
            let actual = eval_type4(&optimized, inputs, *outputs);
            assert_eq!(expected.len(), actual.len(), "source: {source}");
            for (left, right) in expected.iter().zip(actual.iter()) {
                assert!(
                    same_float(*left, *right),
                    "source: {source} expected={left:?} actual={right:?}"
                );
            }
        }
    }

    #[test]
    fn constant_stack_windows_fold_across_stack_operators() {
        let cases: &[(&str, &[f32], usize)] = &[
            ("2 dup dup mul mul", &[], 1),
            ("2 dup mul dup mul", &[], 1),
            ("1.5 cvi dup mul", &[], 1),
            ("1 2 exch add", &[], 1),
            ("5 4 3 2 1 roll", &[], 3),
            ("5 4 3 2 -1 roll", &[], 3),
            ("5 4 3 2 2 roll", &[], 3),
            ("5 4 3 1 copy", &[], 4),
            ("5 4 3 1 index", &[], 4),
            ("5 4 3 5 1 roll", &[], 3),
            ("2 pop 7", &[], 1),
            ("2 pop", &[], 0),
            ("1 dup 2 add mul", &[3.0], 1),
            ("1 2 exch 3 add", &[], 2),
        ];
        for (source, inputs, outputs) in cases {
            let original = program(source);
            let (optimized, stats) = optimize_program(&original);
            if source.contains("5 1 roll") {
                assert_eq!(stats.constant_windows, 0, "source: {source}");
                assert_eq!(optimized, original, "source: {source}");
            } else {
                assert!(
                    stats.constant_windows + stats.peephole_rewrites + stats.windows_rewritten > 0,
                    "source: {source}: {stats:?}"
                );
                assert!(
                    optimized.instructions(optimized.entry()).count()
                        < original.instructions(original.entry()).count(),
                    "source: {source}"
                );
            }
            let expected = eval_type4(&original, inputs, *outputs);
            let actual = eval_type4(&optimized, inputs, *outputs);
            assert_eq!(expected.len(), actual.len(), "source: {source}");
            for (left, right) in expected.iter().zip(actual.iter()) {
                assert!(
                    same_float(*left, *right),
                    "source: {source} expected={left:?} actual={right:?}"
                );
            }
        }

        for (source, inputs, outputs) in [
            ("exch dup exch", &[1.0f32, 2.0f32][..], 2usize),
            ("dup exch", &[3.0f32][..], 2usize),
        ] {
            let original = program(source);
            let (optimized, stats) = optimize_program(&original);
            assert!(stats.peephole_rewrites > 0, "source: {source}");
            assert!(
                optimized.instructions(optimized.entry()).count()
                    < original.instructions(original.entry()).count(),
                "source: {source}"
            );
            let expected = eval_type4(&original, inputs, outputs);
            let actual = eval_type4(&optimized, inputs, outputs);
            assert_eq!(expected, actual, "source: {source}");
        }
    }

    #[test]
    fn stack_rewrites_preserve_type4_underflow_semantics() {
        // These rewrites would assume enough operands are present; the VM
        // treats out-of-range copy/index/roll as a no-op, so the optimizer
        // must not turn them into Dup/Exch.
        for (source, inputs, outputs) in [
            ("2 1 roll", &[][..], 0usize),
            ("2 1 roll", &[7.0f32][..], 1usize),
            ("1 copy", &[][..], 0usize),
            ("0 index", &[][..], 0usize),
        ] {
            let original = program(source);
            let (optimized, _) = optimize_program(&original);
            let expected = eval_type4(&original, inputs, outputs);
            let actual = eval_type4(&optimized, inputs, outputs);
            assert_eq!(expected.len(), actual.len(), "source: {source}");
            for (left, right) in expected.iter().zip(actual.iter()) {
                assert!(
                    same_float(*left, *right),
                    "source: {source} expected={left:?} actual={right:?}"
                );
            }
        }
    }

    #[test]
    fn random_numeric_windows_match_unoptimized_vm() {
        let mut rng = Lcg(0x1234_5678_9abc_def1);
        let constants = [-3.5f32, -1.0, -0.5, 0.25, 0.0, 1.0, 2.0, 3.5, 10.0];
        let unary = [
            "neg", "abs", "sqrt", "floor", "ceiling", "truncate", "round", "cvr", "cvi",
        ];
        let binary = ["add", "sub", "mul", "div", "idiv"];
        let mut rewritten = 0usize;
        for case in 0..240 {
            let inputs = 1 + rng.below(2);
            let input_values: Vec<f32> = (0..inputs)
                .map(|index| constants[(index * 2 + rng.below(constants.len())) % constants.len()])
                .collect();
            let mut depth = inputs;
            let mut parts = Vec::new();
            for _ in 0..(4 + rng.below(9)) {
                let pick = rng.below(100);
                if depth < 2 || pick < 32 {
                    let value = constants[rng.below(constants.len())];
                    parts.push(format!("{value}"));
                    depth += 1;
                } else if pick < 56 {
                    parts.push(unary[rng.below(unary.len())].to_string());
                } else if pick < 72 {
                    let op = unary[rng.below(unary.len())];
                    parts.push(format!("{op} {op}"));
                } else {
                    parts.push(binary[rng.below(binary.len())].to_string());
                    depth -= 1;
                }
            }
            if depth == 0 {
                parts.push("1".to_string());
                depth = 1;
            }
            let source = parts.join(" ");
            let tokens = parse_ps_program(&source).expect("parse generated source");
            let original = crate::ps_ir::compile_tokens(&tokens);
            let (optimized, stats) = optimize_program(&original);
            assert!(
                stats.instructions_after <= stats.instructions_before,
                "case {case} grew\nsource: {source}"
            );
            if stats.windows_rewritten > 0 {
                rewritten += 1;
            }
            let expected = eval_type4(&original, &input_values, depth);
            let actual = eval_type4(&optimized, &input_values, depth);
            assert_eq!(expected.len(), actual.len(), "case {case}: {source}");
            for (index, (left, right)) in expected.iter().zip(actual.iter()).enumerate() {
                assert!(
                    same_float(*left, *right),
                    "case {case} value {index}: {left:?} ({:#x}) vs {right:?} ({:#x})\nsource: {source}\ninputs: {input_values:?}",
                    left.to_bits(),
                    right.to_bits()
                );
            }
        }
        assert!(
            rewritten > 10,
            "generator produced too few rewrites: {rewritten}"
        );
    }

    #[test]
    fn spanned_program_keeps_spans_aligned_after_rewrite() {
        let (tokens, spans) = crate::ps_vm::parse_ps_program_spanned("1 2 add").expect("parse");
        let program = crate::ps_ir::compile_tokens_with_spans(&tokens, Some(&spans));
        let (optimized, _) = optimize_program(&program);
        let count = optimized.instructions(optimized.entry()).count();
        assert!(count < 3);
        for pc in 0..count as u32 {
            assert!(optimized.span(optimized.entry(), pc).is_some());
        }
        assert!(optimized.encode().unwrap().len() < program.encode().unwrap().len());
    }
}
